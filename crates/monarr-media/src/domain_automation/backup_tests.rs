use super::*;
use monarr_clients::TransferRouter;
use monarr_core::config::{ExternalClientsConfig, MediaConfig};
use monarr_core::{EventBus, ImportMode};
use monarr_indexers::IndexerHub;
use tempfile::tempdir;

fn open_mgr(db_path: &Path, mv_root: &Path, tv_root: &Path) -> (Database, MediaManager) {
    let db = Database::open(db_path).unwrap();
    let events = EventBus::default();
    let mgr = MediaManager::new(
        MediaConfig {
            movie_root: mv_root.to_path_buf(),
            tv_root: tv_root.to_path_buf(),
            ..Default::default()
        },
        ImportMode::Hardlink,
        db.clone(),
        StorageEngine::new(db.clone()),
        IndexerHub::from_configs(&[], db.clone(), events.clone()).unwrap(),
        TransferRouter::new(ExternalClientsConfig::default()),
        events,
    );
    (db, mgr)
}

fn seed_item(id: &str, kind: MediaKind, title: &str, root: PathBuf) -> CatalogItem {
    let now = Utc::now();
    CatalogItem {
        id: id.into(),
        kind,
        title: title.into(),
        year: Some(2022),
        external_id: None,
        monitored: true,
        quality_profile: "HD-1080p".into(),
        root_path: root,
        status: "wanted".into(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    }
}

#[tokio::test]
async fn backup_command_persists_isolated_snapshots_and_rejects_preview_and_caller_path() {
    let dir = tempdir().unwrap();
    let db_path = dir.path().join("app.db");
    let mv_root = dir.path().join("movies");
    let tv_root = dir.path().join("tv");
    std::fs::create_dir_all(&mv_root).unwrap();
    std::fs::create_dir_all(&tv_root).unwrap();

    let (db, mgr) = open_mgr(&db_path, &mv_root, &tv_root);
    let before = seed_item(
        "radarr:603",
        MediaKind::Movie,
        "The Matrix",
        mv_root.join("The Matrix"),
    );
    db.upsert_catalog_item(&before).await.unwrap();

    let caller_path = dir.path().join("caller-target.sqlite3");
    let preview_err = mgr
        .arr_compat_command_execute("radarr", json!({ "name": "Backup", "dryRun": true }))
        .await
        .unwrap_err();
    assert!(matches!(preview_err, MonarrError::Parse(_)));
    assert!(!caller_path.exists());

    let backup_dir = dir.path().join("app.db.arr-backups");
    assert!(mgr
        .arr_compat_command_execute("radarr", json!({ "name": "Backup", "path": caller_path }))
        .await
        .is_err());
    assert!(!caller_path.exists() && !backup_dir.exists());

    let unavail_err = mgr
        .arr_compat_command_execute(
            "synthetic",
            json!({ "name": " backup ", "path": caller_path }),
        )
        .await
        .unwrap_err();
    assert!(matches!(unavail_err, MonarrError::ModuleUnavailable(ref d) if d == "synthetic"));
    assert!(!caller_path.exists() && !backup_dir.exists());
    assert!(mgr
        .arr_compat_commands_list("synthetic")
        .await
        .unwrap()
        .as_array()
        .unwrap()
        .is_empty());
    let mut expected_by_domain = Vec::new();
    for domain in ["radarr", "sonarr"] {
        let reply = mgr
            .arr_compat_command_execute(domain, json!({ "name": "Backup" }))
            .await
            .unwrap();
        assert!(!caller_path.exists());
        assert_eq!(reply["status"], "completed");
        assert_eq!(reply["result"], "successful");

        let cmd_id = reply["id"].as_u64().unwrap();
        let entry = &reply["monarrResult"]["backup"];
        let list = mgr.arr_compat_backups_list(domain).await.unwrap();
        let arr = list.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(entry, &arr[0]);

        let name = entry["name"].as_str().unwrap();
        assert_eq!(entry["id"].as_u64(), Some(cmd_id));
        assert_eq!(name, format!("{domain}-{cmd_id}.sqlite3"));
        assert!(!name.contains('/') && !name.contains('\\'));
        assert_eq!(entry["type"], "manual");
        assert!(entry["time"].as_str().is_some_and(|s| !s.is_empty()));
        let snap = backup_dir.join(name);
        assert!(snap.is_file());
        assert_eq!(
            entry["size"].as_u64(),
            Some(std::fs::metadata(&snap).unwrap().len())
        );
        assert!(entry["size"].as_u64().unwrap() > 0);
        expected_by_domain.push((domain, entry.clone(), snap));
    }

    let after = seed_item("sonarr:1001", MediaKind::Tv, "Andor", tv_root.join("Andor"));
    db.upsert_catalog_item(&after).await.unwrap();

    for (domain, _, snapshot) in &expected_by_domain {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(snapshot).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let copy_path = dir.path().join(format!("restored-{domain}.sqlite3"));
        std::fs::copy(snapshot, &copy_path).unwrap();
        let restored = Database::open(&copy_path).unwrap();
        assert!(restored
            .get_catalog_item("radarr:603")
            .await
            .unwrap()
            .is_some());
        assert!(restored
            .get_catalog_item("sonarr:1001")
            .await
            .unwrap()
            .is_none());
        assert_eq!(restored.integrity_check().await.unwrap(), ["ok"]);
    }

    for _ in 0..200 {
        db.insert_arr_command("radarr", "RssSync", &json!({}))
            .await
            .unwrap();
    }
    assert!(db
        .get_arr_command("radarr", expected_by_domain[0].1["id"].as_u64().unwrap())
        .await
        .unwrap()
        .is_none());

    drop((db, mgr));
    let (reopened_db, reopened_mgr) = open_mgr(&db_path, &mv_root, &tv_root);
    assert!(reopened_db
        .get_catalog_item("radarr:603")
        .await
        .unwrap()
        .is_some());
    assert!(reopened_db
        .get_catalog_item("sonarr:1001")
        .await
        .unwrap()
        .is_some());
    for (domain, expected_entry, _) in expected_by_domain {
        let list = reopened_mgr.arr_compat_backups_list(domain).await.unwrap();
        let arr = list.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0], expected_entry);
    }
}

#[tokio::test]
async fn backup_refuses_symlink_dir_and_replaced_inode_without_path_leaks() {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

    let dir = tempdir().unwrap();
    let db_path = dir.path().join("app.db");
    let mv_root = dir.path().join("movies");
    let tv_root = dir.path().join("tv");
    std::fs::create_dir_all(&mv_root).unwrap();
    std::fs::create_dir_all(&tv_root).unwrap();
    let target = dir.path().join("private-target");
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&target)
        .unwrap();
    let backup_dir = dir.path().join("app.db.arr-backups");
    std::os::unix::fs::symlink(&target, &backup_dir).unwrap();

    let (db, mgr) = open_mgr(&db_path, &mv_root, &tv_root);
    let item = seed_item(
        "radarr:603",
        MediaKind::Movie,
        "The Matrix",
        mv_root.join("The Matrix"),
    );
    db.upsert_catalog_item(&item).await.unwrap();

    let dir_s = dir.path().to_string_lossy().to_string();
    let check_no_leak = |s: &str| {
        assert!(
            !s.contains(&dir_s) && !s.contains("app.db") && !s.contains("arr-backups"),
            "leaked path: {s}"
        );
    };

    let err = mgr
        .arr_compat_command_execute("radarr", json!({ "name": "Backup" }))
        .await
        .unwrap_err();
    check_no_leak(&err.to_string());
    let cmds = mgr.arr_compat_commands_list("radarr").await.unwrap();
    let row = cmds
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "Backup")
        .unwrap();
    assert_eq!(row["status"], "failed");
    assert_eq!(row["result"], "unsuccessful");
    check_no_leak(row["message"].as_str().unwrap_or(""));
    check_no_leak(row["monarrResult"]["error"].as_str().unwrap_or(""));
    check_no_leak(
        &mgr.arr_compat_backups_list("radarr")
            .await
            .unwrap_err()
            .to_string(),
    );
    assert!(std::fs::read_dir(&target).unwrap().next().is_none());

    std::fs::remove_file(&backup_dir).unwrap();
    let ok = mgr
        .arr_compat_command_execute("radarr", json!({ "name": "Backup" }))
        .await
        .unwrap();
    assert_eq!(ok["status"], "completed");
    assert_eq!(ok["result"], "successful");
    let snap = backup_dir.join(ok["monarrResult"]["backup"]["name"].as_str().unwrap());
    let list = mgr.arr_compat_backups_list("radarr").await.unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);

    let orig_ino = std::fs::metadata(&snap).unwrap().ino();
    let bytes = std::fs::read(&snap).unwrap();
    let tmp = dir.path().join("replacement.sqlite3");
    std::fs::write(&tmp, &bytes).unwrap();
    std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::rename(&tmp, &snap).unwrap();
    assert_ne!(std::fs::metadata(&snap).unwrap().ino(), orig_ino);
    assert_eq!(std::fs::metadata(&snap).unwrap().len(), bytes.len() as u64);

    check_no_leak(
        &mgr.arr_compat_backups_list("radarr")
            .await
            .unwrap_err()
            .to_string(),
    );
    assert!(db.get_catalog_item("radarr:603").await.unwrap().is_some());
    assert_eq!(db.integrity_check().await.unwrap(), ["ok"]);
    assert!(std::fs::read_dir(&target).unwrap().next().is_none());
}

#[tokio::test]
async fn backup_records_failed_command_on_0500_dir_and_recovers_at_0700() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempdir().unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    std::fs::set_permissions(&base, std::fs::Permissions::from_mode(0o700)).unwrap();
    let db_path = base.join("app.db");
    let mv_root = base.join("movies");
    let tv_root = base.join("tv");
    std::fs::create_dir_all(&mv_root).unwrap();
    std::fs::create_dir_all(&tv_root).unwrap();

    let (db, mgr) = open_mgr(&db_path, &mv_root, &tv_root);
    let item = seed_item(
        "radarr:603",
        MediaKind::Movie,
        "The Matrix",
        mv_root.join("The Matrix"),
    );
    db.upsert_catalog_item(&item).await.unwrap();

    let mut initial_lists = Vec::new();
    for domain in ["radarr", "sonarr"] {
        let ok = mgr
            .arr_compat_command_execute(domain, json!({ "name": "Backup" }))
            .await
            .unwrap();
        assert_eq!(ok["status"], "completed");
        assert_eq!(ok["result"], "successful");
        let list = mgr.arr_compat_backups_list(domain).await.unwrap();
        assert_eq!(list.as_array().unwrap().len(), 1);
        initial_lists.push((domain, list));
    }

    let backup_dir = base.join("app.db.arr-backups");
    std::fs::set_permissions(&backup_dir, std::fs::Permissions::from_mode(0o500)).unwrap();

    let dir_s = dir.path().to_string_lossy().to_string();
    let base_s = base.to_string_lossy().to_string();
    let check_no_leak = |s: &str| {
        assert!(
            !s.contains(&dir_s)
                && !s.contains(&base_s)
                && !s.contains("app.db")
                && !s.contains("arr-backups"),
            "leaked path: {s}"
        );
    };

    for (domain, initial_list) in &initial_lists {
        let preview_err = mgr
            .arr_compat_command_execute(domain, json!({ "name": "Backup", "dryRun": true }))
            .await
            .unwrap_err();
        assert!(matches!(preview_err, MonarrError::Parse(_)));

        let opt_err = mgr
            .arr_compat_command_execute(
                domain,
                json!({ "name": "Backup", "path": base.join("caller.sqlite3") }),
            )
            .await
            .unwrap_err();
        assert!(matches!(opt_err, MonarrError::Parse(_)));

        let reply = mgr
            .arr_compat_command_execute(domain, json!({ "name": "Backup" }))
            .await
            .unwrap();
        let cmd_id = reply["id"].as_u64().unwrap();
        assert_eq!(reply["name"], "Backup");
        assert_eq!(reply["status"], "failed");
        assert_eq!(reply["result"], "unsuccessful");
        assert!(reply["ended"].as_str().is_some_and(|s| !s.is_empty()));
        assert!(reply["monarrResult"]["error"]
            .as_str()
            .is_some_and(|s| !s.is_empty()));
        assert!(reply["monarrResult"].get("backup").is_none());
        check_no_leak(reply["message"].as_str().unwrap_or(""));
        check_no_leak(reply["monarrResult"]["error"].as_str().unwrap_or(""));

        let polled = mgr.arr_compat_command_get(domain, cmd_id).await.unwrap();
        assert_eq!(polled["id"].as_u64(), Some(cmd_id));
        assert_eq!(polled["status"], "failed");
        assert_eq!(polled["result"], "unsuccessful");
        assert_eq!(polled["ended"], reply["ended"]);
        assert_eq!(polled["monarrResult"], reply["monarrResult"]);

        let list_after = mgr.arr_compat_backups_list(domain).await.unwrap();
        assert_eq!(&list_after, initial_list);
    }

    std::fs::set_permissions(&backup_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

    for domain in ["radarr", "sonarr"] {
        let reply = mgr
            .arr_compat_command_execute(domain, json!({ "name": "Backup" }))
            .await
            .unwrap();
        let cmd_id = reply["id"].as_u64().unwrap();
        assert_eq!(reply["status"], "completed");
        assert_eq!(reply["result"], "successful");

        let polled = mgr.arr_compat_command_get(domain, cmd_id).await.unwrap();
        assert_eq!(polled["status"], "completed");
        assert_eq!(polled["result"], "successful");

        let list = mgr.arr_compat_backups_list(domain).await.unwrap();
        assert_eq!(list.as_array().unwrap().len(), 2);
    }
}
