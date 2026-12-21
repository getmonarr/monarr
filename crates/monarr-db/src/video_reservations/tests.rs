use super::*;
use crate::Database;
use chrono::Utc;
use monarr_core::{
    CatalogItem, CatalogNode, CatalogNodeKind, MediaKind, NodeStatus, Result, TransferBackendKind,
    TransferBinding, TransferBindingState, TransferInfo, TransferState,
};
use serde_json::json;
use std::path::Path;
use tempfile::tempdir;

fn db_err(err: impl std::fmt::Display) -> monarr_core::MonarrError {
    monarr_core::MonarrError::Database(err.to_string())
}

fn tv_item(id: &str, root: &Path) -> CatalogItem {
    let now = Utc::now();
    CatalogItem {
        id: id.into(),
        kind: MediaKind::Tv,
        title: "Fixture Show".into(),
        year: Some(2024),
        external_id: None,
        monitored: true,
        quality_profile: "HD-1080p".into(),
        root_path: root.to_path_buf(),
        status: "wanted".into(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    }
}

fn episode_node(id: &str, item_id: &str, season: i32, episode: i32) -> CatalogNode {
    let now = Utc::now();
    CatalogNode {
        id: id.into(),
        catalog_item_id: item_id.into(),
        parent_node_id: None,
        node_kind: CatalogNodeKind::Episode,
        index_number: Some(season),
        secondary_index: Some(episode),
        title: format!("S{season:02}E{episode:02}"),
        monitored: true,
        air_or_release_at: None,
        status: NodeStatus::Wanted,
        cutoff_met: false,
        domain_meta: json!({}),
        created_at: now,
        updated_at: now,
    }
}

fn movie_item(id: &str, title: &str, year: Option<u16>, root: &Path) -> CatalogItem {
    let now = Utc::now();
    CatalogItem {
        id: id.into(),
        kind: MediaKind::Movie,
        title: title.into(),
        year,
        external_id: None,
        monitored: true,
        quality_profile: "HD-1080p".into(),
        root_path: root.to_path_buf(),
        status: "wanted".into(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    }
}

fn binding(
    id: &str,
    info_hash: &str,
    item_id: &str,
    node_ids: Vec<String>,
    release_title: &str,
) -> TransferBinding {
    let now = Utc::now();
    TransferBinding {
        id: id.into(),
        info_hash: info_hash.into(),
        catalog_item_id: item_id.into(),
        node_ids,
        indexer_id: Some("idx-1".into()),
        release_title: release_title.into(),
        grab_score: Some(100),
        grab_cf_score: 0,
        grab_explanation: json!({}),
        state: TransferBindingState::Snatched,
        hnr_protected: false,
        blocklisted: false,
        blocklist_reason: None,
        created_at: now,
        updated_at: now,
    }
}

fn accept_info(attempt: &crate::TorrentAttempt, remote_id: &str) -> TransferInfo {
    TransferInfo {
        id: remote_id.into(),
        info_hash: attempt.info_hash.clone(),
        backend: TransferBackendKind::Qbittorrent,
        instance_id: attempt.instance_id.clone(),
        state: TransferState::Downloading,
        tags: vec![attempt.marker()],
        ..Default::default()
    }
}

async fn stalled_pack(db: &Database, root: &Path) -> Result<TransferBinding> {
    db.upsert_catalog_item(&tv_item("sonarr:123", root)).await?;
    for ep in 1..=3 {
        db.upsert_catalog_node(&episode_node(
            &format!("sonarr:123:s01e0{ep}"),
            "sonarr:123",
            1,
            ep,
        ))
        .await?;
    }
    let source = binding(
        "original",
        &"01".repeat(20),
        "sonarr:123",
        (1..=3).map(|ep| format!("sonarr:123:s01e0{ep}")).collect(),
        "Fixture.Show.S01.720p.WEB-GRP",
    );
    let attempt = db
        .reserve_torrent(
            TransferBackendKind::Qbittorrent,
            "qbit-1",
            Some("tv-sonarr".into()),
            &source,
        )
        .await?;
    assert!(db.stall_recovery_reserved_nodes(&source).await?.is_none());
    let mut receipt = accept_info(&attempt, &source.info_hash);
    receipt.is_private = true;
    db.accept_torrent(&source.id, &receipt).await?;
    Ok(db
        .bindings_for_attempt(&source.info_hash, Some(&source.id))
        .await?
        .remove(0))
}

fn alternate(source: &TransferBinding, hash: &str, nodes: &[String]) -> TransferBinding {
    let mut alt = binding(
        hash,
        &hash.repeat(20),
        &source.catalog_item_id,
        nodes.to_vec(),
        "Fixture.Show.S01.720p.WEB-ALT",
    );
    alt.grab_explanation = json!({"cleanuperr_recovery_v1":source.id});
    alt
}

#[tokio::test]
async fn stall_recovery_serializes_pack_and_single_claims_and_retains_source() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("db");
    let db = Database::open(&path)?;
    let source = stalled_pack(&db, dir.path()).await?;
    let category = Some("tv-sonarr".to_owned());
    let pack = alternate(&source, "02", &source.node_ids);
    let single = alternate(&source, "03", &source.node_ids[..1]);
    assert!(db
        .stall_recovery_reserved_nodes(&source)
        .await?
        .unwrap()
        .is_empty());
    // Legacy leases ended at acceptance. Later closures cannot authorize
    // recovery, even when the rest of the reservation still matches.
    db.with_conn(|conn| {
        conn.execute_batch("UPDATE release_reservations SET ended_at='2026-01-01T00:00:00Z'")
            .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await?;
    assert!(db.stall_recovery_reserved_nodes(&source).await?.is_none());
    db.with_conn(|conn| {
        conn.execute_batch("UPDATE release_reservations SET ended_at=updated_at")
            .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await?;
    assert!(db
        .stall_recovery_reserved_nodes(&source)
        .await?
        .unwrap()
        .is_empty());
    // Same target still blocks an ordinary dispatch. A paired reservation
    // covers the exact season until the client *confirms* rejection.
    assert!(db
        .reserve_torrent(
            TransferBackendKind::Qbittorrent,
            "qbit-1",
            category.clone(),
            &pack
        )
        .await
        .is_err());
    let (pending, rev) = db
        .reserve_stall_recovery_torrent(&source, "qbit-1", category.clone(), &pack, None, None)
        .await?;
    assert!(db
        .reserve_stall_recovery_torrent(&source, "qbit-1", category.clone(), &single, None, None,)
        .await
        .is_err());
    assert!(
        db.reject_torrent_fenced(&pending.reference()?, Some(rev))
            .await?
    );
    let (one, rev) = db
        .reserve_stall_recovery_torrent(&source, "qbit-1", category.clone(), &single, None, None)
        .await?;
    db.accept_torrent_fenced(&one.job_id, &accept_info(&one, &one.info_hash), Some(rev))
        .await?;
    assert!(db.stall_recovery_reserved_nodes(&single).await?.is_none());
    db.update_transfer_import_state(&single, TransferBindingState::Imported)
        .await?;
    drop(db);

    let db = Database::open(&path)?;
    let held = db.stall_recovery_reserved_nodes(&source).await?.unwrap();
    assert_eq!(held, HashSet::from([source.node_ids[0].clone()]));
    let again = alternate(&source, "04", &source.node_ids[..1]);
    for duplicate in [&again, &pack] {
        assert!(db
            .reserve_stall_recovery_torrent(
                &source,
                "qbit-1",
                category.clone(),
                duplicate,
                None,
                None,
            )
            .await
            .is_err());
    }
    let sibling = alternate(&source, "05", &source.node_ids[1..2]);
    db.reserve_stall_recovery_torrent(&source, "qbit-1", category, &sibling, None, None)
        .await?;
    let retained = db
        .bindings_for_attempt(&source.info_hash, Some(&source.id))
        .await?;
    assert!(
        matches!(&retained[..], [b] if b.hnr_protected && !b.blocklisted && b.state == TransferBindingState::Snatched)
    );
    Ok(())
}

#[tokio::test]
async fn stall_recovery_rechecks_scope_identity_and_competing_fetch() -> Result<()> {
    let dir = tempdir()?;
    let db = Database::open_in_memory()?;
    let source = stalled_pack(&db, dir.path()).await?;
    let category = Some("tv-sonarr".to_owned());
    let pack = alternate(&source, "02", &source.node_ids);
    let stale = TransferBinding {
        id: "stale".into(),
        ..source.clone()
    };
    assert!(db.stall_recovery_reserved_nodes(&stale).await?.is_none());
    for invalid in [
        alternate(&source, "01", &source.node_ids),
        alternate(&source, "02", &source.node_ids[..2]),
        alternate(&source, "02", &["other-episode".into()]),
        alternate(&source, "02", &[]),
        alternate(&stale, "02", &source.node_ids),
    ] {
        assert!(db
            .reserve_stall_recovery_torrent(
                &source,
                "qbit-1",
                category.clone(),
                &invalid,
                None,
                None,
            )
            .await
            .is_err());
    }
    assert!(db
        .reserve_stall_recovery_torrent(&source, "qbit-2", category.clone(), &pack, None, None,)
        .await
        .is_err());
    let (lease, rev, _, _) = db
        .reserve_canonical_release(
            "catalog",
            Some("idx-2"),
            None,
            "Fixture.Show.S01E03.720p.WEB-B",
            Some(&"ab".repeat(20)),
            Some("sonarr:123:sonarr:123:s01e03"),
            false,
            Some("sonarr:123"),
        )
        .await?;
    assert!(db
        .reserve_stall_recovery_torrent(&source, "qbit-1", category.clone(), &pack, None, None,)
        .await
        .is_err());
    db.release_canonical_reservation(&lease, Some(rev), "released")
        .await?;
    assert!(db
        .stall_recovery_reserved_nodes(&source)
        .await?
        .unwrap()
        .is_empty());
    db.update_transfer_import_state(&source, TransferBindingState::ReadyToImport)
        .await?;
    assert!(db
        .reserve_stall_recovery_torrent(&source, "qbit-1", category, &pack, None, None,)
        .await
        .is_err());
    Ok(())
}

async fn assert_tv_dispatch_blocked(db: &Database, item_id: &str, node_id: &str) -> Result<()> {
    let target = binding(
        "second-grab",
        &"b2".repeat(20),
        item_id,
        vec![node_id.into()],
        "Fixture.Show.S01E01.1080p",
    );
    assert!(db.tv_acquisition_blocked(item_id, &target.node_ids).await?);
    assert!(matches!(
        db.reserve_torrent_target(
            TransferBackendKind::Qbittorrent,
            "qbit-1",
            None,
            &target,
            false
        )
        .await,
        Err(MonarrError::Policy(_))
    ));
    assert!(matches!(
        db.bind_usenet_intent("usenet", &target).await,
        Err(MonarrError::Policy(_))
    ));
    Ok(())
}

#[tokio::test]
async fn tv_file_on_another_listing_blocks_dispatch_but_distinct_provider_id_is_safe() -> Result<()>
{
    let dir = tempdir()?;
    let db = Database::open_in_memory()?;
    let mut owner = tv_item("legacy", &dir.path().join("old"));
    owner.metadata_json = json!({"tvdb_id": 101});
    db.upsert_catalog_item(&owner).await?;
    std::fs::create_dir(&owner.root_path)?;
    let path = owner.root_path.join("Fixture.Show.S01E01.mkv");
    std::fs::write(&path, b"local video")?;
    let metadata = std::fs::metadata(&path)?;
    db.insert_media_file(&crate::MediaFileEntry::discovered(
        &owner.id, path, &metadata,
    ))
    .await?;

    // Even the preferred Sonarr listing must wait until the file moves into
    // its catalog ownership. The old listing has no episode links yet.
    let mut second = tv_item("sonarr:101", &dir.path().join("new"));
    second.title = "Renamed Show".into();
    second.metadata_json = json!({"tvdb_id": 101});
    db.upsert_catalog_item(&second).await?;
    db.upsert_catalog_node(&episode_node("second-ep", &second.id, 1, 1))
        .await?;
    assert_tv_dispatch_blocked(&db, &second.id, "second-ep").await?;

    let mut distinct = tv_item("other", &dir.path().join("other"));
    distinct.metadata_json = json!({"tvdb_id": 202});
    db.upsert_catalog_item(&distinct).await?;
    db.upsert_catalog_node(&episode_node("other-ep", &distinct.id, 1, 1))
        .await?;
    let other = binding(
        "other-grab",
        &"c3".repeat(20),
        &distinct.id,
        vec!["other-ep".into()],
        "Fixture.Show.S01E01.1080p",
    );
    db.bind_usenet_intent("usenet", &other).await?;
    Ok(())
}

#[tokio::test]
async fn tv_duplicate_added_during_pending_reservation_cannot_dispatch_again() -> Result<()> {
    let dir = tempdir()?;
    let db = Database::open_in_memory()?;
    let mut original = tv_item("legacy", &dir.path().join("old"));
    original.metadata_json = json!({"tvdb_id": 101});
    db.upsert_catalog_item(&original).await?;
    db.upsert_catalog_node(&episode_node("original-ep", &original.id, 1, 1))
        .await?;
    let first = binding(
        "original-grab",
        &"a1".repeat(20),
        &original.id,
        vec!["original-ep".into()],
        "Fixture.Show.S01E01.720p",
    );
    db.reserve_torrent_target(
        TransferBackendKind::Qbittorrent,
        "qbit-1",
        None,
        &first,
        false,
    )
    .await?;

    // The newer listing sorts first, so blocking it requires checking the
    // outstanding attempt under the older listing's different episode ID.
    let mut second = tv_item("sonarr:101", &dir.path().join("new"));
    second.external_id = Some("tvdb:101".into());
    db.upsert_catalog_item(&second).await?;
    db.upsert_catalog_node(&episode_node("second-ep", &second.id, 1, 1))
        .await?;
    assert_tv_dispatch_blocked(&db, &second.id, "second-ep").await
}

#[tokio::test]
async fn tv_orphan_filesystem_listing_cannot_dispatch() -> Result<()> {
    let dir = tempdir()?;
    let db = Database::open_in_memory()?;
    let mut orphan = tv_item("fs:tv:orphan", dir.path());
    orphan.metadata_json = json!({"source_app":"filesystem","tvdb_id":101});
    db.upsert_catalog_item(&orphan).await?;
    db.upsert_catalog_node(&episode_node("orphan-ep", &orphan.id, 1, 1))
        .await?;
    assert_tv_dispatch_blocked(&db, &orphan.id, "orphan-ep").await
}

#[tokio::test]
async fn tv_torrent_vs_usenet_same_episode_and_season_pack_enforced_after_reopen() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("tv-contention.db");
    let driver = TransferBackendKind::Qbittorrent;

    {
        let db = Database::open(&path)?;
        db.upsert_catalog_item(&tv_item("tv-1", dir.path())).await?;
        for ep in 1..=3 {
            db.upsert_catalog_node(&episode_node(&format!("ep-{ep}"), "tv-1", 1, ep))
                .await?;
        }
        let b1 = binding(
            "bt-1",
            &"11".repeat(20),
            "tv-1",
            vec!["ep-1".into()],
            "Show.S01E01.1080p.WEB-DL-GRP",
        );
        db.reserve_torrent_target(driver, "qbit-1", None, &b1, false)
            .await?;
    }

    let db = Database::open(&path)?;
    // Same episode via Usenet (different hash) must be denied after reopen.
    let nzb_ep1 = binding(
        "nzb-ep1",
        &"22".repeat(20),
        "tv-1",
        vec!["ep-1".into()],
        "Show.S01E01.1080p.WEB-DL-NZB",
    );
    assert!(db.bind_usenet_intent("usenet", &nzb_ep1).await.is_err());

    // Season pack overlapping ep-1 via Usenet must be denied.
    let nzb_pack = binding(
        "nzb-pack-12",
        &"33".repeat(20),
        "tv-1",
        vec!["ep-1".into(), "ep-2".into()],
        "Show.S01.1080p.WEB-DL-NZB",
    );
    assert!(db.bind_usenet_intent("usenet", &nzb_pack).await.is_err());

    // Pinned torrent targeting the same episode with a different hash must also be denied.
    let pinned_ep1 = binding(
        "bt-pin-1",
        &"44".repeat(20),
        "tv-1",
        vec!["ep-1".into()],
        "Show.S01E01.1080p.WEB-DL-ALT",
    );
    assert!(db
        .reserve_pinned_torrent_target(driver, "qbit-2", None, &pinned_ep1)
        .await
        .is_err());

    // Usenet wins a disjoint season pack [ep-2, ep-3]; after reopen, torrent for ep-2 is denied.
    let nzb_pack_23 = binding(
        "nzb-pack-23",
        &"55".repeat(20),
        "tv-1",
        vec!["ep-2".into(), "ep-3".into()],
        "Show.S01.Part2.1080p.WEB-DL-NZB",
    );
    db.bind_usenet_intent("usenet", &nzb_pack_23).await?;
    drop(db);

    let db = Database::open(&path)?;
    let bt_ep2 = binding(
        "bt-ep2",
        &"66".repeat(20),
        "tv-1",
        vec!["ep-2".into()],
        "Show.S01E02.1080p.WEB-DL-GRP",
    );
    assert!(db
        .reserve_torrent_target(driver, "qbit-1", None, &bt_ep2, false)
        .await
        .is_err());

    let nodes = db
        .with_conn(|conn| {
            VideoReservations::read(conn, "tv-1").map(|r| r.tv_nodes().unwrap_or_default())
        })
        .await?;
    assert!(nodes.contains("ep-1"));
    assert!(nodes.contains("ep-2"));
    assert!(nodes.contains("ep-3"));
    Ok(())
}

#[tokio::test]
async fn tv_raw_season_and_episode_claims_overlap_in_both_directions() -> Result<()> {
    let dir = tempdir()?;
    let db = Database::open_in_memory()?;
    let driver = TransferBackendKind::Qbittorrent;
    db.upsert_catalog_item(&tv_item("show", dir.path())).await?;
    for (id, number, kind) in [
        ("season", 1, CatalogNodeKind::Season),
        ("specials", 0, CatalogNodeKind::Special),
    ] {
        let mut season = episode_node(id, "show", number, 1);
        season.node_kind = kind;
        season.secondary_index = None;
        db.upsert_catalog_node(&season).await?;
    }
    // Explicit parents can be the only season information. Other imports
    // store just the season number and omit the parent link.
    let mut linked = episode_node("linked", "show", 1, 1);
    linked.parent_node_id = Some("season".into());
    linked.index_number = None;
    db.upsert_catalog_node(&linked).await?;
    for (id, season, episode) in [("implicit", 1, 2), ("special-1", 0, 1), ("special-2", 0, 2)] {
        db.upsert_catalog_node(&episode_node(id, "show", season, episode))
            .await?;
    }
    let grab = |id: &str, hash: &str| {
        binding(
            id,
            &hash.repeat(20),
            "show",
            vec![id.into()],
            "Fixture.Show",
        )
    };
    db.reserve_torrent_target(driver, "qbit-1", None, &grab("season", "11"), false)
        .await?;
    for (id, hash) in [("linked", "22"), ("implicit", "33")] {
        assert!(matches!(
            db.bind_usenet_intent("usenet", &grab(id, hash)).await,
            Err(MonarrError::Policy(_))
        ));
    }
    db.bind_usenet_intent("usenet", &grab("special-1", "44"))
        .await?;
    assert!(matches!(
        db.reserve_torrent_target(driver, "qbit-1", None, &grab("specials", "55"), false)
            .await,
        Err(MonarrError::Policy(_))
    ));
    db.with_conn(|conn| {
        let reserved = VideoReservations::read(conn, "show")?.tv_nodes().unwrap();
        assert!(reserved.contains("linked") && reserved.contains("implicit"));
        assert!(reserved.contains("specials") && !reserved.contains("special-2"));
        Ok(())
    })
    .await?;
    db.reserve_torrent_target(driver, "qbit-1", None, &grab("special-2", "66"), false)
        .await?;
    Ok(())
}

#[tokio::test]
async fn tv_unresolved_reservation_holds_the_series() -> Result<()> {
    let dir = tempdir()?;
    let db = Database::open_in_memory()?;
    db.upsert_catalog_item(&tv_item("show", dir.path())).await?;
    for ep in 1..=2 {
        db.upsert_catalog_node(&episode_node(&format!("ep-{ep}"), "show", 1, ep))
            .await?;
    }
    let first = binding(
        "first",
        &"11".repeat(20),
        "show",
        vec!["ep-1".into()],
        "Fixture.Show.S01E01",
    );
    db.bind_usenet_intent("usenet", &first).await?;
    db.with_conn(|conn| {
        conn.execute("DELETE FROM catalog_nodes WHERE id='ep-1'", [])
            .map_err(db_err)?;
        assert!(VideoReservations::read(conn, "show")?.tv_nodes().is_none());
        Ok(())
    })
    .await?;
    let other = binding(
        "second",
        &"22".repeat(20),
        "show",
        vec!["ep-2".into()],
        "Fixture.Show.S01E02",
    );
    assert!(matches!(
        db.reserve_torrent_target(
            TransferBackendKind::Qbittorrent,
            "qbit-1",
            None,
            &other,
            false
        )
        .await,
        Err(MonarrError::Policy(_))
    ));
    Ok(())
}

#[tokio::test]
async fn tv_disjoint_episodes_succeed_across_torrent_pinned_and_usenet() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("tv-disjoint.db");
    let driver = TransferBackendKind::Qbittorrent;

    let db = Database::open(&path)?;
    db.upsert_catalog_item(&tv_item("tv-1", dir.path())).await?;
    for ep in 1..=3 {
        db.upsert_catalog_node(&episode_node(&format!("ep-{ep}"), "tv-1", 1, ep))
            .await?;
    }

    let b1 = binding(
        "bt-1",
        &"a1".repeat(20),
        "tv-1",
        vec!["ep-1".into()],
        "Show.S01E01.1080p-GRP",
    );
    let b2 = binding(
        "nzb-2",
        &"b2".repeat(20),
        "tv-1",
        vec!["ep-2".into()],
        "Show.S01E02.1080p-NZB",
    );
    let b3 = binding(
        "bt-pin-3",
        &"c3".repeat(20),
        "tv-1",
        vec!["ep-3".into()],
        "Show.S01E03.1080p-GRP",
    );

    db.reserve_torrent_target(driver, "qbit-1", None, &b1, false)
        .await?;
    db.bind_usenet_intent("usenet", &b2).await?;
    db.reserve_pinned_torrent_target(driver, "qbit-2", None, &b3)
        .await?;
    drop(db);

    let db = Database::open(&path)?;
    let nodes = db
        .with_conn(|conn| {
            VideoReservations::read(conn, "tv-1").map(|r| r.tv_nodes().unwrap_or_default())
        })
        .await?;
    assert_eq!(nodes.len(), 3);
    for ep in ["ep-1", "ep-2", "ep-3"] {
        assert!(nodes.contains(ep));
    }
    Ok(())
}

#[tokio::test]
async fn movies_nodeless_edition_and_dual_band_rules() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("movies.db");
    let driver = TransferBackendKind::Qbittorrent;

    {
        let db = Database::open(&path)?;
        let mut dune_item = movie_item("mv-dune", "Dune", Some(2021), dir.path());
        dune_item.metadata_json = json!({ "allow_dual_version": true });
        db.upsert_catalog_item(&dune_item).await?;
        let mut br_item = movie_item("mv-br", "Blade Runner 2049", Some(2017), dir.path());
        br_item.metadata_json = json!({ "allow_dual_version": true });
        db.upsert_catalog_item(&br_item).await?;
        db.upsert_catalog_item(&movie_item("mv-arr", "Arrival", Some(2016), dir.path()))
            .await?;
        db.upsert_catalog_item(&movie_item("mv-disabled", "Tenet", Some(2020), dir.path()))
            .await?;
        let mut enabled_unk_item =
            movie_item("mv-enabled-unk", "Interstellar", Some(2014), dir.path());
        enabled_unk_item.metadata_json = json!({ "allow_dual_version": true });
        db.upsert_catalog_item(&enabled_unk_item).await?;

        let mut b_std = binding(
            "bt-std",
            &"aa".repeat(20),
            "mv-dune",
            Vec::new(),
            "Dune.2021.1080p.BluRay.x264-GRP",
        );
        b_std.grab_explanation = json!({ "parsed": { "resolution": "r1080p" } });
        db.reserve_torrent_target(driver, "qbit-1", None, &b_std, false)
            .await?;

        let mut b_uhd = binding(
            "bt-uhd",
            &"ab".repeat(20),
            "mv-br",
            Vec::new(),
            "Blade.Runner.2049.2017.2160p.UHD.BluRay.x265-GRP",
        );
        b_uhd.grab_explanation = json!({ "parsed": { "resolution": "r2160p" } });
        db.reserve_torrent_target(driver, "qbit-1", None, &b_uhd, false)
            .await?;

        let b_unknown_res = binding(
            "bt-unk",
            &"ac".repeat(20),
            "mv-arr",
            Vec::new(),
            "Arrival.2016.BluRay.x264-GRP",
        );
        db.reserve_torrent_target(driver, "qbit-1", None, &b_unknown_res, false)
            .await?;

        let mut b_disabled_std = binding(
            "bt-disabled-std",
            &"ad".repeat(20),
            "mv-disabled",
            Vec::new(),
            "Tenet.2020.1080p.BluRay.x264-GRP",
        );
        b_disabled_std.grab_explanation = json!({ "parsed": { "resolution": "r1080p" } });
        db.reserve_torrent_target(driver, "qbit-1", None, &b_disabled_std, false)
            .await?;

        let b_enabled_unk = binding(
            "bt-enabled-unk",
            &"ae".repeat(20),
            "mv-enabled-unk",
            Vec::new(),
            "Interstellar.2014.BluRay.x264-GRP",
        );
        db.reserve_torrent_target(driver, "qbit-1", None, &b_enabled_unk, false)
            .await?;
    }

    let db = Database::open(&path)?;

    // Node-less same edition with different hash denied across torrent & Usenet.
    let same_ed_bt = binding(
        "bt-same-ed",
        &"bb".repeat(20),
        "mv-dune",
        Vec::new(),
        "Dune.2021.1080p.WEB-DL.H264-OTHER",
    );
    assert!(db
        .reserve_torrent_target(driver, "qbit-2", None, &same_ed_bt, false)
        .await
        .is_err());

    let same_ed_nzb = binding(
        "nzb-same-ed",
        &"cc".repeat(20),
        "mv-dune",
        Vec::new(),
        "Dune.2021.1080p.REMUX-OTHER",
    );
    assert!(db.bind_usenet_intent("usenet", &same_ed_nzb).await.is_err());

    // Distinct edition allowed.
    let dir_cut = binding(
        "bt-dc",
        &"dd".repeat(20),
        "mv-dune",
        Vec::new(),
        "Dune.2021.Directors.Cut.1080p.BluRay.x264-GRP",
    );
    db.reserve_torrent_target(driver, "qbit-1", None, &dir_cut, false)
        .await?;

    let imax_nzb = binding(
        "nzb-imax",
        &"ee".repeat(20),
        "mv-dune",
        Vec::new(),
        "Dune.2021.IMAX.1080p.WEB-DL-GRP",
    );
    db.bind_usenet_intent("usenet", &imax_nzb).await?;

    // Dual-band opt-in: explicitly known r1080p vs r2160p allowed, same band or missing denied.
    db.with_conn(|conn| {
        let dune = VideoReservations::read(conn, "mv-dune")?;
        assert!(dune.blocks_movie("Dune.2021.1080p.REMUX-TEST", &[], None));
        assert!(!dune.blocks_movie("Dune.2021.Extended.1080p.BluRay-TEST", &[], None));
        assert!(!dune.blocks_movie("Dune.2021.2160p.UHD.BluRay-TEST", &[], Some(true)));
        assert!(dune.blocks_movie("Dune.2021.1080p.WEB-DL-TEST", &[], Some(false)));
        assert!(dune.blocks_movie("Dune.2021.BluRay-TEST", &[], None));

        let br = VideoReservations::read(conn, "mv-br")?;
        assert!(!br.blocks_movie("Blade.Runner.2049.2017.1080p.BluRay-TEST", &[], Some(false)));
        assert!(br.blocks_movie("Blade.Runner.2049.2017.2160p.WEB-DL-TEST", &[], Some(true)));
        assert!(br.blocks_movie("Blade.Runner.2049.2017.BluRay-TEST", &[], None));

        let arr = VideoReservations::read(conn, "mv-arr")?;
        assert!(arr.blocks_movie("Arrival.2016.2160p.UHD.BluRay-TEST", &[], Some(true)));
        assert!(arr.blocks_movie("Arrival.2016.1080p.BluRay-TEST", &[], Some(false)));
        assert!(arr.blocks_movie("Arrival.2016.BluRay-TEST", &[], None));

        let disabled = VideoReservations::read(conn, "mv-disabled")?;
        assert!(disabled.blocks_movie("Tenet.2020.2160p.UHD.BluRay-TEST", &[], Some(true)));
        assert!(disabled.blocks_movie("Tenet.2020.1080p.BluRay-TEST", &[], Some(false)));

        let enabled_unk = VideoReservations::read(conn, "mv-enabled-unk")?;
        assert!(enabled_unk.blocks_movie(
            "Interstellar.2014.2160p.UHD.BluRay-TEST",
            &[],
            Some(true)
        ));
        assert!(enabled_unk.blocks_movie("Interstellar.2014.1080p.BluRay-TEST", &[], Some(false)));
        Ok(())
    })
    .await?;

    let mut disabled_uhd = binding(
        "bt-disabled-uhd",
        &"af".repeat(20),
        "mv-disabled",
        Vec::new(),
        "Tenet.2020.2160p.UHD.BluRay-TEST",
    );
    disabled_uhd.grab_explanation = json!({ "parsed": { "resolution": "r2160p" } });
    assert!(db
        .reserve_torrent_target(driver, "qbit-2", None, &disabled_uhd, false)
        .await
        .is_err());

    let mut enabled_unk_uhd = binding(
        "bt-enabled-unk-uhd",
        &"ba".repeat(20),
        "mv-enabled-unk",
        Vec::new(),
        "Interstellar.2014.2160p.UHD.BluRay-TEST",
    );
    enabled_unk_uhd.grab_explanation = json!({ "parsed": { "resolution": "r2160p" } });
    assert!(db
        .reserve_torrent_target(driver, "qbit-2", None, &enabled_unk_uhd, false)
        .await
        .is_err());

    Ok(())
}

#[tokio::test]
async fn terminal_failed_rejected_retry_and_stale_held_allow_new_reservation() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("terminal-retry.db");
    let driver = TransferBackendKind::Qbittorrent;

    let db = Database::open(&path)?;
    db.upsert_catalog_item(&tv_item("tv-1", dir.path())).await?;
    for ep in 1..=3 {
        db.upsert_catalog_node(&episode_node(&format!("ep-{ep}"), "tv-1", 1, ep))
            .await?;
    }

    // 1. Rejected torrent attempt clears reservation for retry.
    let bt_rej = binding(
        "bt-rej",
        &"1a".repeat(20),
        "tv-1",
        vec!["ep-1".into()],
        "Show.S01E01.1080p-GRP",
    );
    let a_rej = db
        .reserve_torrent_target(driver, "qbit-1", None, &bt_rej, false)
        .await?;
    let bt_comp = binding(
        "bt-comp",
        &"1b".repeat(20),
        "tv-1",
        vec!["ep-1".into()],
        "Show.S01E01.1080p-ALT",
    );
    assert!(db
        .reserve_torrent_target(driver, "qbit-1", None, &bt_comp, false)
        .await
        .is_err());
    assert!(db.reject_torrent(&a_rej.reference()?).await?);

    // 2. Failed unsubmitted Usenet binding clears reservation for retry.
    let nzb_fail = binding(
        "nzb-fail",
        &"2a".repeat(20),
        "tv-1",
        vec!["ep-2".into()],
        "Show.S01E02.1080p-NZB",
    );
    db.bind_usenet_intent("usenet", &nzb_fail).await?;
    let bt_comp2 = binding(
        "bt-comp-2",
        &"2b".repeat(20),
        "tv-1",
        vec!["ep-2".into()],
        "Show.S01E02.1080p-ALT",
    );
    assert!(db
        .reserve_torrent_target(driver, "qbit-1", None, &bt_comp2, false)
        .await
        .is_err());
    db.fail_unsubmitted_usenet_binding(&nzb_fail.id).await?;

    // 3. Stale held binding (accepted then removed -> state='held', ended_at IS NOT NULL).
    let bt_held = binding(
        "bt-held",
        &"3a".repeat(20),
        "tv-1",
        vec!["ep-3".into()],
        "Show.S01E03.1080p-GRP",
    );
    let a_held = db
        .reserve_torrent_target(driver, "qbit-1", None, &bt_held, false)
        .await?;
    db.accept_torrent(&a_held.job_id, &accept_info(&a_held, "remote-held"))
        .await?;
    db.confirm_torrent_removal(&a_held.reference()?).await?;
    drop(db);

    let db = Database::open(&path)?;
    let held_state: String = db
        .with_conn(|conn| {
            conn.query_row(
                "SELECT state FROM transfer_bindings WHERE id = 'bt-held'",
                [],
                |row| row.get(0),
            )
            .map_err(db_err)
        })
        .await?;
    assert_eq!(held_state, "held");

    // Retries after reopen succeed on all three episodes.
    db.reserve_torrent_target(driver, "qbit-1", None, &bt_comp, false)
        .await?;
    let nzb_retry = binding(
        "nzb-retry",
        &nzb_fail.info_hash,
        "tv-1",
        vec!["ep-2".into()],
        "Show.S01E02.1080p-NZB",
    );
    db.bind_usenet_intent("usenet", &nzb_retry).await?;
    let bt_after_held = binding(
        "bt-after-held",
        &"3b".repeat(20),
        "tv-1",
        vec!["ep-3".into()],
        "Show.S01E03.1080p-ALT",
    );
    db.reserve_torrent_target(driver, "qbit-1", None, &bt_after_held, false)
        .await?;
    Ok(())
}

#[tokio::test]
async fn unknown_target_rejected() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("unknown-target.db");
    let driver = TransferBackendKind::Qbittorrent;
    let db = Database::open(&path)?;

    let missing_bt = binding(
        "bt-missing",
        &"41".repeat(20),
        "missing-item",
        vec!["missing-ep".into()],
        "Missing.S01E01.1080p-GRP",
    );
    assert!(db
        .reserve_torrent_target(driver, "qbit-1", None, &missing_bt, false)
        .await
        .is_err());
    assert!(db
        .reserve_pinned_torrent_target(driver, "qbit-1", None, &missing_bt)
        .await
        .is_err());

    let missing_nzb = binding(
        "nzb-missing",
        &"42".repeat(20),
        "missing-item",
        Vec::new(),
        "Missing.Movie.2024.1080p-NZB",
    );
    assert!(db.bind_usenet_intent("usenet", &missing_nzb).await.is_err());
    Ok(())
}

#[tokio::test]
async fn caller_automatic_pinned_explicit_and_manual_ownership() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("caller-modes.db");
    let driver = TransferBackendKind::Qbittorrent;
    let db = Database::open(&path)?;

    db.upsert_catalog_item(&movie_item("mv-own", "Heat", Some(1995), dir.path()))
        .await?;
    db.upsert_catalog_item(&tv_item("tv-own", dir.path()))
        .await?;
    db.upsert_catalog_node(&episode_node("ep-1", "tv-own", 1, 1))
        .await?;

    // Automatic vs Pinned: same-hash duplicate across clients is blocked.
    let auto_hash = "51".repeat(20);
    let b_auto1 = binding(
        "bt-auto-1",
        &auto_hash,
        "mv-own",
        Vec::new(),
        "Heat.1995.1080p.BluRay-GRP",
    );
    let b_auto2 = binding(
        "bt-auto-2",
        &auto_hash,
        "mv-own",
        Vec::new(),
        "Heat.1995.1080p.BluRay-GRP",
    );
    db.reserve_torrent_target(driver, "qbit-1", None, &b_auto1, false)
        .await?;
    assert!(db
        .reserve_torrent_target(driver, "qbit-2", None, &b_auto2, false)
        .await
        .is_err());
    assert!(db
        .reserve_pinned_torrent_target(driver, "qbit-2", None, &b_auto2)
        .await
        .is_err());

    // Explicit owner choice preserves same-hash independent ownership between clients only.
    let exp_hash = "52".repeat(20);
    let b_exp1 = binding(
        "bt-exp-1",
        &exp_hash,
        "tv-own",
        vec!["ep-1".into()],
        "Show.S01E01.1080p-GRP",
    );
    let b_exp2 = binding(
        "bt-exp-2",
        &exp_hash,
        "tv-own",
        vec!["ep-1".into()],
        "Show.S01E01.1080p-GRP",
    );
    let b_exp_diff_hash = binding(
        "bt-exp-3",
        &"53".repeat(20),
        "tv-own",
        vec!["ep-1".into()],
        "Show.S01E01.1080p-OTHER",
    );
    db.reserve_torrent_target(driver, "qbit-1", None, &b_exp1, true)
        .await?;
    db.reserve_torrent_target(driver, "qbit-2", None, &b_exp2, true)
        .await?;
    assert!(db
        .reserve_torrent_target(driver, "qbit-3", None, &b_exp_diff_hash, true)
        .await
        .is_err());

    db.with_conn(move |conn| {
        assert!(!conflicts(conn, &b_exp2, true)?);
        assert!(conflicts(conn, &b_exp2, false)?);
        assert!(conflicts(conn, &b_exp_diff_hash, true)?);
        Ok(())
    })
    .await?;

    // Manual torrent blocks automatic catalog claim on the same hash, not other hashes.
    let manual_hash = "54".repeat(20);
    db.reserve_manual_torrent(driver, "qbit-1", None, &manual_hash)
        .await?;
    let b_same_manual = binding(
        "bt-man-same",
        &manual_hash,
        "mv-own",
        Vec::new(),
        "Heat.1995.Directors.Cut.1080p.BluRay-GRP",
    );
    assert!(db
        .reserve_torrent_target(driver, "qbit-2", None, &b_same_manual, false)
        .await
        .is_err());
    let b_other_ed = binding(
        "bt-man-other",
        &"55".repeat(20),
        "mv-own",
        Vec::new(),
        "Heat.1995.Directors.Cut.1080p.BluRay-GRP",
    );
    db.reserve_torrent_target(driver, "qbit-1", None, &b_other_ed, false)
        .await?;

    Ok(())
}

#[tokio::test]
async fn movie_standard_with_node_blocks_nodeless_standard_same_release() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("movie-node-std.db");
    let driver = TransferBackendKind::Qbittorrent;
    let db = Database::open(&path)?;

    db.upsert_catalog_item(&movie_item(
        "mv-node-std",
        "Inception",
        Some(2010),
        dir.path(),
    ))
    .await?;

    let mut b_with_node = binding(
        "bt-node-std",
        &"61".repeat(20),
        "mv-node-std",
        vec!["node-mv-1".into()],
        "Inception.2010.1080p.BluRay.x264-GRP",
    );
    b_with_node.grab_explanation = json!({ "parsed": { "resolution": "r1080p" } });
    db.reserve_torrent_target(driver, "qbit-1", None, &b_with_node, false)
        .await?;

    let mut nodeless_bt = binding(
        "bt-nodeless-std",
        &"62".repeat(20),
        "mv-node-std",
        Vec::new(),
        "Inception.2010.1080p.BluRay.x264-GRP",
    );
    nodeless_bt.grab_explanation = json!({ "parsed": { "resolution": "r1080p" } });
    assert!(db
        .reserve_torrent_target(driver, "qbit-2", None, &nodeless_bt, false)
        .await
        .is_err());

    let mut nodeless_nzb = binding(
        "nzb-nodeless-std",
        &"63".repeat(20),
        "mv-node-std",
        Vec::new(),
        "Inception.2010.1080p.BluRay.x264-GRP",
    );
    nodeless_nzb.grab_explanation = json!({ "parsed": { "resolution": "r1080p" } });
    assert!(db
        .bind_usenet_intent("usenet", &nodeless_nzb)
        .await
        .is_err());

    db.with_conn(|conn| {
        let reservations = VideoReservations::read(conn, "mv-node-std")?;
        assert!(reservations.blocks_movie(
            "Inception.2010.1080p.BluRay.x264-GRP",
            &[],
            Some(false)
        ));
        assert!(!reservations.blocks_movie(
            "Inception.2010.IMAX.1080p.BluRay.x264-GRP",
            &[],
            Some(false)
        ));
        Ok(())
    })
    .await?;

    let nodeless_imax = binding(
        "bt-nodeless-imax",
        &"64".repeat(20),
        "mv-node-std",
        Vec::new(),
        "Inception.2010.IMAX.1080p.BluRay.x264-GRP",
    );
    db.reserve_torrent_target(driver, "qbit-1", None, &nodeless_imax, false)
        .await?;

    Ok(())
}

#[tokio::test]
async fn tv_same_hash_explicit_requires_same_target_and_explicit_incumbent() -> Result<()> {
    let dir = tempdir()?;
    let path = dir.path().join("tv-same-hash-explicit.db");
    let driver = TransferBackendKind::Qbittorrent;
    let db = Database::open(&path)?;

    db.upsert_catalog_item(&tv_item("tv-1", dir.path())).await?;
    db.upsert_catalog_item(&tv_item("tv-2", dir.path())).await?;
    db.upsert_catalog_node(&episode_node("ep-1", "tv-1", 1, 1))
        .await?;
    db.upsert_catalog_node(&episode_node("ep-2", "tv-1", 1, 2))
        .await?;
    db.upsert_catalog_node(&episode_node("ep-21", "tv-2", 1, 1))
        .await?;

    let exp_hash = "71".repeat(20);
    let b_exp_1 = binding(
        "bt-tv-exp-1",
        &exp_hash,
        "tv-1",
        vec!["ep-1".into()],
        "Show.S01E01.1080p-GRP",
    );
    let b_exp_same_target = binding(
        "bt-tv-exp-2",
        &exp_hash,
        "tv-1",
        vec!["ep-1".into()],
        "Show.S01E01.1080p-GRP",
    );
    let b_exp_diff_node = binding(
        "bt-tv-exp-diff-node",
        &exp_hash,
        "tv-1",
        vec!["ep-2".into()],
        "Show.S01E02.1080p-GRP",
    );
    let b_exp_diff_item = binding(
        "bt-tv-exp-diff-item",
        &exp_hash,
        "tv-2",
        vec!["ep-21".into()],
        "OtherShow.S01E01.1080p-GRP",
    );

    db.reserve_torrent_target(driver, "qbit-1", None, &b_exp_1, true)
        .await?;
    db.reserve_torrent_target(driver, "qbit-2", None, &b_exp_same_target, true)
        .await?;
    assert!(db
        .reserve_torrent_target(driver, "qbit-3", None, &b_exp_diff_node, true)
        .await
        .is_err());
    assert!(db
        .reserve_torrent_target(driver, "qbit-4", None, &b_exp_diff_item, true)
        .await
        .is_err());

    let auto_hash = "72".repeat(20);
    let b_auto_incumbent = binding(
        "bt-tv-auto-1",
        &auto_hash,
        "tv-1",
        vec!["ep-2".into()],
        "Show.S01E02.1080p-GRP",
    );
    let b_exp_over_auto = binding(
        "bt-tv-exp-over-auto",
        &auto_hash,
        "tv-1",
        vec!["ep-2".into()],
        "Show.S01E02.1080p-GRP",
    );
    db.reserve_torrent_target(driver, "qbit-1", None, &b_auto_incumbent, false)
        .await?;
    assert!(db
        .reserve_torrent_target(driver, "qbit-2", None, &b_exp_over_auto, true)
        .await
        .is_err());

    Ok(())
}
