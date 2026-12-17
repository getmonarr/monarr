use super::{test_monarr_config, TempDirGuard};
use crate::runtime::*;
use chrono::Utc;
use monarr_core::{
    CatalogItem, CatalogNode, CatalogNodeKind, MediaKind, ModuleId, MonarrError, NodeStatus,
};
use monarr_db::{MediaFileDetailsRow, MediaFileEntry};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::time::Duration;

fn make_catalog_item(id: &str, kind: MediaKind, title: &str, root: &Path) -> CatalogItem {
    let now = Utc::now();
    CatalogItem {
        id: id.to_string(),
        kind,
        title: title.to_string(),
        year: Some(2024),
        external_id: None,
        monitored: true,
        quality_profile: "lossless".to_string(),
        root_path: root.to_path_buf(),
        status: "wanted".to_string(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    }
}

fn make_track_node(
    id: &str,
    item_id: &str,
    edition_id: &str,
    medium: i32,
    position: i32,
    recording_id: &str,
) -> CatalogNode {
    let now = Utc::now();
    CatalogNode {
        id: id.to_string(),
        catalog_item_id: item_id.to_string(),
        parent_node_id: Some(edition_id.to_string()),
        node_kind: CatalogNodeKind::Track,
        index_number: Some(position),
        secondary_index: Some(medium),
        title: format!("Track {id}"),
        monitored: true,
        air_or_release_at: None,
        status: NodeStatus::Wanted,
        cutoff_met: false,
        domain_meta: json!({ "recording_id": recording_id }),
        created_at: now,
        updated_at: now,
    }
}

#[tokio::test]
async fn cp_library_item_provenance_exposes_music_multi_disc_obligations_and_missing_file() {
    let tmp = TempDirGuard::new("monarr-music-prov");
    let root = tmp.0.join("music-mount").join("Artist MultiDisc");
    fs::create_dir_all(root.join("ed-deluxe/disc1")).unwrap();
    fs::create_dir_all(root.join("ed-deluxe/disc2")).unwrap();
    fs::create_dir_all(root.join("ed-standard/disc1")).unwrap();

    let item = make_catalog_item("artist-prov-1", MediaKind::Music, "Artist MultiDisc", &root);

    // Gated when media-music module is disabled in runtime config.
    {
        let mut disabled_cfg = test_monarr_config(&tmp.0);
        disabled_cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        disabled_cfg.modules.music_catalog = false;
        let rt_disabled = MonarrRuntime::build(disabled_cfg).await.unwrap();
        rt_disabled.db.upsert_catalog_item(&item).await.unwrap();
        let err = rt_disabled
            .cp_library_item_provenance(&item.id)
            .await
            .unwrap_err();
        assert!(
            matches!(err, MonarrError::ModuleDisabled(ModuleId::MediaMusic)),
            "expected ModuleDisabled(MediaMusic), got {err:?}"
        );
        rt_disabled.shutdown(Duration::from_secs(3)).await;
    }

    let mut cfg = test_monarr_config(&tmp.0);
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.modules.music_catalog = true;
    let rt = MonarrRuntime::build(cfg).await.unwrap();

    // Insert nodes out of order to verify deterministic (edition, medium, position) ordering.
    let n_std_d1 = make_track_node(
        "node-ed-standard-d1-t1",
        &item.id,
        "ed-standard",
        1,
        1,
        "rec-shared",
    );
    let n_deluxe_d2 = make_track_node(
        "node-ed-deluxe-d2-t1",
        &item.id,
        "ed-deluxe",
        2,
        1,
        "rec-shared",
    );
    let n_deluxe_d1 = make_track_node(
        "node-ed-deluxe-d1-t1",
        &item.id,
        "ed-deluxe",
        1,
        1,
        "rec-shared",
    );
    rt.db
        .upsert_catalog_nodes_batch(&[n_std_d1.clone(), n_deluxe_d2.clone(), n_deluxe_d1.clone()])
        .await
        .unwrap();

    let p_deluxe_d1 = root.join("ed-deluxe/disc1/01.flac");
    let p_deluxe_d2 = root.join("ed-deluxe/disc2/01.flac");
    let p_std_d1 = root.join("ed-standard/disc1/01.flac");
    fs::write(&p_deluxe_d1, b"deluxe-d1-audio").unwrap();
    fs::write(&p_deluxe_d2, b"deluxe-d2-audio").unwrap();
    fs::write(&p_std_d1, b"std-d1-audio").unwrap();

    let f_deluxe_d1 = MediaFileEntry::discovered(
        &item.id,
        p_deluxe_d1.clone(),
        &fs::metadata(&p_deluxe_d1).unwrap(),
    );
    let f_deluxe_d2 = MediaFileEntry::discovered(
        &item.id,
        p_deluxe_d2.clone(),
        &fs::metadata(&p_deluxe_d2).unwrap(),
    );
    let f_std_d1 = MediaFileEntry::discovered(
        &item.id,
        p_std_d1.clone(),
        &fs::metadata(&p_std_d1).unwrap(),
    );
    rt.db
        .register_verified_media(
            std::slice::from_ref(&item),
            vec![f_deluxe_d1.clone(), f_deluxe_d2.clone(), f_std_d1.clone()],
        )
        .await
        .unwrap();

    let now = Utc::now();
    for (file, node, edition) in [
        (&f_deluxe_d1, &n_deluxe_d1, "ed-deluxe"),
        (&f_deluxe_d2, &n_deluxe_d2, "ed-deluxe"),
        (&f_std_d1, &n_std_d1, "ed-standard"),
    ] {
        rt.db
            .upsert_media_file_details(&MediaFileDetailsRow {
                media_file_id: file.id.clone(),
                node_ids: vec![node.id.clone()],
                quality_json: json!({ "quality": "flac" }),
                custom_formats_json: json!([]),
                release_group: None,
                scene_name: None,
                edition: Some(edition.to_string()),
                languages_json: json!([]),
                original_file_path: None,
                updated_at: now,
            })
            .await
            .unwrap();
    }

    let val = rt.cp_library_item_provenance(&item.id).await.unwrap();
    assert_eq!(val["coverage"]["complete"], true);

    let music = &val["music"];
    assert_eq!(music["complete"], true);
    assert_eq!(music["covered_count"], 3);
    assert_eq!(music["missing_count"], 0);
    let obligations = music["obligations"].as_array().unwrap();
    assert_eq!(obligations.len(), 3);
    assert_eq!(obligations[0]["node_id"], n_deluxe_d1.id);
    assert_eq!(obligations[0]["edition_id"], "ed-deluxe");
    assert_eq!(obligations[0]["medium"], 1);
    assert_eq!(obligations[0]["position"], 1);
    assert_eq!(obligations[0]["covered"], true);
    assert_eq!(obligations[0]["relative_path"], "ed-deluxe/disc1/01.flac");

    assert_eq!(obligations[1]["node_id"], n_deluxe_d2.id);
    assert_eq!(obligations[1]["edition_id"], "ed-deluxe");
    assert_eq!(obligations[1]["medium"], 2);
    assert_eq!(obligations[1]["covered"], true);
    assert_eq!(obligations[1]["relative_path"], "ed-deluxe/disc2/01.flac");

    assert_eq!(obligations[2]["node_id"], n_std_d1.id);
    assert_eq!(obligations[2]["edition_id"], "ed-standard");
    assert_eq!(obligations[2]["medium"], 1);
    assert_eq!(obligations[2]["covered"], true);
    assert_eq!(obligations[2]["relative_path"], "ed-standard/disc1/01.flac");

    let root_str = root.to_string_lossy();
    let music_serialized = music.to_string();
    assert!(
        !music_serialized.contains(root_str.as_ref()),
        "music detail must not expose raw mount paths"
    );
    for ob in obligations {
        let rel = ob["relative_path"].as_str().unwrap();
        assert!(!Path::new(rel).is_absolute());
    }

    // Remove one file on disk; missing file check must mark only that occurrence missing.
    fs::remove_file(&p_deluxe_d2).unwrap();
    let after = rt.cp_library_item_provenance(&item.id).await.unwrap();
    assert_eq!(after["coverage"]["complete"], false);
    assert_eq!(after["music"]["complete"], false);
    assert_eq!(after["music"]["covered_count"], 2);
    assert_eq!(after["music"]["missing_count"], 1);
    assert_eq!(after["music"]["missing_node_ids"], json!([n_deluxe_d2.id]));
    let after_obs = after["music"]["obligations"].as_array().unwrap();
    assert_eq!(after_obs[0]["covered"], true);
    assert_eq!(after_obs[1]["covered"], false);
    assert!(after_obs[1].get("relative_path").is_none_or(Value::is_null));
    assert_eq!(after_obs[2]["covered"], true);

    rt.shutdown(Duration::from_secs(3)).await;
}

#[tokio::test]
async fn cp_library_item_provenance_preserves_nonmusic_and_music_helper_rejects_nonmusic() {
    let tmp = TempDirGuard::new("monarr-nonmusic-prov");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.modules.music_catalog = true;
    let rt = MonarrRuntime::build(cfg).await.unwrap();

    let movie_root = tmp.0.join("movies/Example (2024)");
    fs::create_dir_all(&movie_root).unwrap();
    let movie = make_catalog_item("movie-prov-1", MediaKind::Movie, "Example", &movie_root);
    rt.db.upsert_catalog_item(&movie).await.unwrap();

    let prov = rt.cp_library_item_provenance(&movie.id).await.unwrap();
    assert_eq!(prov["item"]["kind"], "movie");
    assert!(prov.get("music").is_none());

    let err = super::super::control_media::music_provenance_detail(&rt.db, &movie.id)
        .await
        .unwrap_err();
    assert!(
        matches!(err, MonarrError::Policy(_)),
        "expected Policy error for non-music item, got {err:?}"
    );

    rt.shutdown(Duration::from_secs(3)).await;
}

#[tokio::test]
async fn cp_manual_import_execute_permits_music_only_and_preserves_not_found() {
    let tmp = TempDirGuard::new("monarr-music-manual-import-only");
    let downloads = tmp.0.join("downloads");
    let music_mount = tmp.0.join("music-mount");
    let artist_root = music_mount.join("Artist One");
    fs::create_dir_all(&downloads).unwrap();
    fs::create_dir_all(&artist_root).unwrap();

    let src_flac = downloads.join("Artist.One.01.flac");
    const SILENCE_FLAC: &[u8] = b"fLaC\x80\0\0\"\x02@\x02@\0\0\r\0\0\r\x01\xf4\0\xf0\0\0\x01\x90\
        kC\x1b\xf2\xda|\x93\x12\xb3\xe5\xc2\x1eg\xf6Y\x1b\xff\xf8t\x08\0\x01\x8f$\0\0\0}_";
    fs::write(&src_flac, SILENCE_FLAC).unwrap();

    let mut cfg = test_monarr_config(&tmp.0);
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.general.lock_runtime_mutations = false;
    cfg.modules.media_tv = false;
    cfg.modules.media_movies = false;
    cfg.modules.music_catalog = true;
    cfg.media.music_root = music_mount.clone();
    cfg.storage.download_roots = vec![downloads.clone()];
    cfg.storage.media_roots = vec![music_mount];
    let rt = MonarrRuntime::build(cfg).await.unwrap();

    let music_item = make_catalog_item(
        "music-import-1",
        MediaKind::Music,
        "Artist One",
        &artist_root,
    );
    rt.db.upsert_catalog_item(&music_item).await.unwrap();
    let now = Utc::now();
    let edition_node = CatalogNode {
        id: "music-import-ed-1".to_string(),
        catalog_item_id: music_item.id.clone(),
        parent_node_id: None,
        node_kind: CatalogNodeKind::Edition,
        index_number: None,
        secondary_index: None,
        title: "Edition One".to_string(),
        monitored: true,
        air_or_release_at: None,
        status: NodeStatus::Wanted,
        cutoff_met: false,
        domain_meta: json!({}),
        created_at: now,
        updated_at: now,
    };
    let track_node = CatalogNode {
        id: "music-import-trk-1".to_string(),
        catalog_item_id: music_item.id.clone(),
        parent_node_id: Some(edition_node.id.clone()),
        node_kind: CatalogNodeKind::Track,
        index_number: Some(1),
        secondary_index: Some(1),
        title: "Track One".to_string(),
        monitored: true,
        air_or_release_at: None,
        status: NodeStatus::Wanted,
        cutoff_met: false,
        domain_meta: json!({}),
        created_at: now,
        updated_at: now,
    };
    rt.db
        .upsert_catalog_nodes_batch(&[edition_node, track_node.clone()])
        .await
        .unwrap();

    let res = rt
        .cp_manual_import_execute(json!({
            "items": [{
                "path": src_flac.to_string_lossy(),
                "catalog_item_id": music_item.id,
                "node_ids": [track_node.id],
            }]
        }))
        .await
        .unwrap();
    assert_eq!(res["imported"].as_array().unwrap().len(), 1);
    assert!(res["failed"].as_array().unwrap().is_empty());
    assert_eq!(
        rt.db
            .list_media_files(Some(music_item.id.clone()))
            .await
            .unwrap()
            .len(),
        1
    );

    // Unknown/not-found catalog item fails closed with NotFound at preflight.
    let missing_err = rt
        .cp_manual_import_execute(json!({
            "items": [{
                "path": src_flac.to_string_lossy(),
                "catalog_item_id": "nonexistent-music-item",
            }]
        }))
        .await
        .unwrap_err();
    assert!(
        matches!(missing_err, MonarrError::NotFound(_)),
        "expected NotFound for unknown catalog item, got {missing_err:?}"
    );

    // Restricted catalog kind fails closed on write and remains hidden/indistinguishable
    // from absent even if a legacy `kind = 'adult'` row exists in SQLite.
    let restricted_root = tmp.0.join("restricted-mount/Item");
    fs::create_dir_all(&restricted_root).unwrap();
    let restricted = make_catalog_item(
        "restricted-import-1",
        MediaKind::Adult,
        "Restricted Item",
        &restricted_root,
    );
    let upsert_err = rt.db.upsert_catalog_item(&restricted).await.unwrap_err();
    assert!(
        matches!(upsert_err, MonarrError::Policy(_)),
        "expected Policy rejecting restricted kind upsert, got {upsert_err:?}"
    );
    let restricted_id = restricted.id.clone();
    let restricted_root_str = restricted_root.to_string_lossy().to_string();
    let now_rfc3339 = Utc::now().to_rfc3339();
    rt.db
        .with_conn(move |conn| {
            conn.execute(
                "INSERT INTO catalog_items \
                 (id, kind, title, year, external_id, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at) \
                 VALUES (?1, 'adult', 'Restricted Item', 2024, NULL, 1, 'lossless', ?2, 'wanted', '{}', ?3, ?3)",
                monarr_db::rusqlite::params![restricted_id, restricted_root_str, now_rfc3339],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();
    let restricted_err = rt
        .cp_manual_import_execute(json!({
            "items": [{
                "path": src_flac.to_string_lossy(),
                "catalog_item_id": restricted.id,
            }]
        }))
        .await
        .unwrap_err();
    assert!(
        matches!(restricted_err, MonarrError::NotFound(_)),
        "expected NotFound hiding restricted kind indistinguishable from absent, got {restricted_err:?}"
    );

    rt.shutdown(Duration::from_secs(3)).await;
}

#[tokio::test]
async fn cp_manual_import_execute_rejects_disabled_kinds_and_mixed_batches_with_zero_partial_effects(
) {
    // 1. Enabled TV must not import disabled Music, and mixed [TV, Music] must leave zero partial effects.
    {
        let tmp = TempDirGuard::new("monarr-manual-import-disabled-music");
        let downloads = tmp.0.join("downloads");
        let tv_mount = tmp.0.join("tv-mount");
        let music_mount = tmp.0.join("music-mount");
        let tv_root = tv_mount.join("Show One");
        let artist_root = music_mount.join("Artist Disabled");
        fs::create_dir_all(&downloads).unwrap();
        fs::create_dir_all(&tv_root).unwrap();
        fs::create_dir_all(&artist_root).unwrap();

        let src_tv = downloads.join("Show.One.S01E01.1080p.mkv");
        let src_music = downloads.join("Artist.Disabled.01.flac");
        fs::write(&src_tv, b"fake-mkv-bytes").unwrap();
        fs::write(&src_music, b"fake-flac-bytes").unwrap();

        let mut cfg = test_monarr_config(&tmp.0);
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.media_tv = true;
        cfg.modules.media_movies = false;
        cfg.modules.music_catalog = false;
        cfg.media.tv_root = tv_mount.clone();
        cfg.media.music_root = music_mount.clone();
        cfg.storage.download_roots = vec![downloads];
        cfg.storage.media_roots = vec![tv_mount, music_mount];
        let rt = MonarrRuntime::build(cfg).await.unwrap();

        let tv_item = make_catalog_item("tv-import-1", MediaKind::Tv, "Show One", &tv_root);
        let music_item = make_catalog_item(
            "music-disabled-1",
            MediaKind::Music,
            "Artist Disabled",
            &artist_root,
        );
        rt.db.upsert_catalog_item(&tv_item).await.unwrap();
        rt.db.upsert_catalog_item(&music_item).await.unwrap();

        let single_err = rt
            .cp_manual_import_execute(json!({
                "items": [{
                    "path": src_music.to_string_lossy(),
                    "catalog_item_id": music_item.id,
                }]
            }))
            .await
            .unwrap_err();
        assert!(
            matches!(
                single_err,
                MonarrError::ModuleDisabled(ModuleId::MediaMusic)
            ),
            "expected ModuleDisabled(MediaMusic), got {single_err:?}"
        );

        let mixed_err = rt
            .cp_manual_import_execute(json!({
                "items": [
                    {
                        "path": src_tv.to_string_lossy(),
                        "catalog_item_id": tv_item.id,
                    },
                    {
                        "path": src_music.to_string_lossy(),
                        "catalog_item_id": music_item.id,
                    }
                ]
            }))
            .await
            .unwrap_err();
        assert!(
            matches!(mixed_err, MonarrError::ModuleDisabled(ModuleId::MediaMusic)),
            "expected ModuleDisabled(MediaMusic) on mixed batch, got {mixed_err:?}"
        );
        assert!(
            rt.db
                .list_media_files(Some(tv_item.id.clone()))
                .await
                .unwrap()
                .is_empty(),
            "mixed preflight failure must leave zero partial TV imports"
        );
        assert!(
            rt.db
                .list_media_files(Some(music_item.id.clone()))
                .await
                .unwrap()
                .is_empty(),
            "mixed preflight failure must leave zero partial Music imports"
        );

        rt.shutdown(Duration::from_secs(3)).await;
    }

    // 2. Enabled Music must not import disabled TV, and mixed [Music, TV] must leave zero partial effects.
    {
        let tmp = TempDirGuard::new("monarr-manual-import-disabled-tv");
        let downloads = tmp.0.join("downloads");
        let tv_mount = tmp.0.join("tv-mount");
        let music_mount = tmp.0.join("music-mount");
        let tv_root = tv_mount.join("Show Disabled");
        let artist_root = music_mount.join("Artist Enabled");
        fs::create_dir_all(&downloads).unwrap();
        fs::create_dir_all(&tv_root).unwrap();
        fs::create_dir_all(&artist_root).unwrap();

        let src_tv = downloads.join("Show.Disabled.S01E01.1080p.mkv");
        let src_music = downloads.join("Artist.Enabled.01.flac");
        fs::write(&src_tv, b"fake-mkv-bytes").unwrap();
        fs::write(&src_music, b"fake-flac-bytes").unwrap();

        let mut cfg = test_monarr_config(&tmp.0);
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.media_tv = false;
        cfg.modules.media_movies = false;
        cfg.modules.music_catalog = true;
        cfg.media.tv_root = tv_mount.clone();
        cfg.media.music_root = music_mount.clone();
        cfg.storage.download_roots = vec![downloads];
        cfg.storage.media_roots = vec![tv_mount, music_mount];
        let rt = MonarrRuntime::build(cfg).await.unwrap();

        let music_item = make_catalog_item(
            "music-enabled-2",
            MediaKind::Music,
            "Artist Enabled",
            &artist_root,
        );
        let tv_item = make_catalog_item("tv-disabled-2", MediaKind::Tv, "Show Disabled", &tv_root);
        rt.db.upsert_catalog_item(&music_item).await.unwrap();
        rt.db.upsert_catalog_item(&tv_item).await.unwrap();

        let mixed_err = rt
            .cp_manual_import_execute(json!({
                "items": [
                    {
                        "path": src_music.to_string_lossy(),
                        "catalog_item_id": music_item.id,
                    },
                    {
                        "path": src_tv.to_string_lossy(),
                        "catalog_item_id": tv_item.id,
                    }
                ]
            }))
            .await
            .unwrap_err();
        assert!(
            matches!(mixed_err, MonarrError::ModuleDisabled(ModuleId::MediaTv)),
            "expected ModuleDisabled(MediaTv) on mixed batch, got {mixed_err:?}"
        );
        assert!(
            rt.db
                .list_media_files(Some(music_item.id.clone()))
                .await
                .unwrap()
                .is_empty(),
            "mixed preflight failure must leave zero partial Music imports"
        );

        rt.shutdown(Duration::from_secs(3)).await;
    }

    // 3. Mixed mutation-policy failure (TV unlocked in shadow, Music locked) must leave zero partial effects,
    //    and DB errors during preflight must fail closed.
    {
        let tmp = TempDirGuard::new("monarr-manual-import-shadow-and-db");
        let downloads = tmp.0.join("downloads");
        let tv_mount = tmp.0.join("tv-mount");
        let music_mount = tmp.0.join("music-mount");
        let tv_root = tv_mount.join("Show Shadow");
        let artist_root = music_mount.join("Artist Locked");
        fs::create_dir_all(&downloads).unwrap();
        fs::create_dir_all(&tv_root).unwrap();
        fs::create_dir_all(&artist_root).unwrap();

        let src_tv = downloads.join("Show.Shadow.S01E01.1080p.mkv");
        let src_music = downloads.join("Artist.Locked.01.flac");
        fs::write(&src_tv, b"fake-mkv-bytes").unwrap();
        fs::write(&src_music, b"fake-flac-bytes").unwrap();

        let mut cfg = test_monarr_config(&tmp.0);
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        cfg.general.lock_runtime_mutations = true;
        cfg.general.allow_tv_mutations_in_shadow = true;
        cfg.modules.media_tv = true;
        cfg.modules.media_movies = false;
        cfg.modules.music_catalog = true;
        cfg.media.tv_root = tv_mount.clone();
        cfg.media.music_root = music_mount.clone();
        cfg.storage.download_roots = vec![downloads];
        cfg.storage.media_roots = vec![tv_mount, music_mount];
        let rt = MonarrRuntime::build(cfg).await.unwrap();

        let tv_item = make_catalog_item("tv-shadow-3", MediaKind::Tv, "Show Shadow", &tv_root);
        let music_item = make_catalog_item(
            "music-locked-3",
            MediaKind::Music,
            "Artist Locked",
            &artist_root,
        );
        rt.db.upsert_catalog_item(&tv_item).await.unwrap();
        rt.db.upsert_catalog_item(&music_item).await.unwrap();

        let policy_err = rt
            .cp_manual_import_execute(json!({
                "items": [
                    {
                        "path": src_tv.to_string_lossy(),
                        "catalog_item_id": tv_item.id,
                    },
                    {
                        "path": src_music.to_string_lossy(),
                        "catalog_item_id": music_item.id,
                    }
                ]
            }))
            .await
            .unwrap_err();
        assert!(
            matches!(policy_err, MonarrError::Policy(_)),
            "expected Policy error when Music is locked in shadow, got {policy_err:?}"
        );
        assert!(
            rt.db
                .list_media_files(Some(tv_item.id.clone()))
                .await
                .unwrap()
                .is_empty(),
            "shadow policy preflight failure must leave zero partial TV imports"
        );

        rt.db
            .with_conn(|c| {
                c.execute("DROP TABLE catalog_items;", [])
                    .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        let db_err = rt
            .cp_manual_import_execute(json!({
                "items": [{
                    "path": src_music.to_string_lossy(),
                    "catalog_item_id": music_item.id,
                }]
            }))
            .await
            .unwrap_err();
        assert!(
            matches!(db_err, MonarrError::Database(_)),
            "DB error during preflight must fail closed, got {db_err:?}"
        );

        rt.shutdown(Duration::from_secs(3)).await;
    }
}
