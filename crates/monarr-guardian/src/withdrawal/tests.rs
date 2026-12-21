//! Exercise the scheduled path through the production qBittorrent HTTP client.
//! Nothing outside this test's temporary directory and loopback server is used.
#![cfg(unix)]

use super::*;
use crate::withdrawal_proof::tests::publish;
use axum::{
    extract::State,
    http::Uri,
    routing::{get, post},
    Json, Router,
};
use monarr_clients::TransferRouter;
use monarr_core::{
    config::{ExternalClientsConfig, GuardianConfig, QbittorrentConfig},
    EventBus, MediaKind, ScheduledWriteGate,
};
use monarr_db::Database;
use serde_json::Value;
use std::{collections::BTreeMap, fs, sync::Mutex};

#[derive(Clone, Copy, PartialEq)]
enum Scenario {
    Normal,
    Storage,
    Reader,
    Alias,
    Revoked,
}

struct Permit(Option<Database>);
impl ScheduledWriteGate for Permit {
    fn check_write_authority<'a>(
        &'a self,
        action: &'a str,
        _: Option<MediaKind>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            assert!(matches!(action, "guardian_withdrawal" | "library_storage"));
            if let Some(db) = &self.0 {
                if db.get_kv("guardian.withdrawal.v1.old.1").await?.is_some() {
                    return Err(MonarrError::Policy("writer revoked".into()));
                }
            }
            Ok(())
        })
    }
}

#[derive(Clone)]
struct ClientState {
    torrent: Value,
    deletes: Arc<Mutex<Vec<String>>>,
    alias: Option<std::path::PathBuf>,
}

fn trackers(storage: bool) -> Value {
    if storage {
        return json!([{"url":"https://tracker.example/announce","status":2,"tier":0,"msg":"","num_seeds":6}]);
    }
    json!([{"url":"https://tracker.example/announce","status":4,"tier":0,"msg":"Unregistered torrent"}])
}

fn files() -> Value {
    json!([{"name":"old.mkv","index":0,"size":8,"progress":1.0,"priority":1}])
}

async fn info(State(s): State<ClientState>, uri: Uri) -> Json<Value> {
    let mut row = s.torrent;
    if !s.deletes.lock().unwrap().is_empty() {
        let Some(alias) = s.alias else {
            return Json(json!([]));
        };
        row["hash"] = json!("d".repeat(40));
        row["save_path"] = json!(alias);
        row["content_path"] = json!(alias.join("old.mkv"));
    }
    let query = uri.query().unwrap_or_default();
    if query.contains("includeTrackers=true") {
        row["trackers"] = trackers(row["has_tracker_error"] == false);
    }
    if query.contains("includeFiles=true") {
        row["files"] = files();
    }
    Json(json!([row]))
}

async fn detach(State(s): State<ClientState>, body: String) -> &'static str {
    s.deletes.lock().unwrap().push(body);
    "Ok."
}

async fn exercise(scenario: Scenario) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let base = tmp.path().canonicalize()?;
    let db = Database::open_in_memory()?;
    let old = publish(&db, &base, false).await?;
    let hash = old.info_hash.clone();
    let seed = &old.files[0].path;
    let library = base.join("library/old.mkv");
    let identity = StorageEngine::inspect_file(seed)?;
    let (a, b) = StorageEngine::superseded_destinations(&library, seed, &identity)?;
    let deletes = Arc::new(Mutex::new(Vec::new()));
    let alias = (scenario == Scenario::Alias).then(|| base.join("other-mount"));
    if let Some(path) = &alias {
        std::os::unix::fs::symlink(&old.save_path, path)?;
    }
    // qBittorrent may omit the current tracker when none is working.
    // Its identity and failure must then come from the live tracker list.
    // Use a healthy tracker for interruption and recovery paths. An
    // unregistered tracker can never prove five peers will remain.
    let storage = scenario != Scenario::Normal;
    let server_state = ClientState {
        torrent: json!({
            "hash":hash,"name":"old.mkv","category":"movies","tags":"monarr-old",
            "save_path":old.save_path,"content_path":seed,"progress":1.0,"amount_left":0,
            "size":8,"downloaded":8,"uploaded":16,"ratio":2.0,"state":"stalledUP",
            "added_on":Utc::now().timestamp()-500000,"seeding_time":400000,"private":true,
            "tracker":if storage {"https://tracker.example/announce"} else {""},"has_tracker_error":!storage,"num_complete":6
        }),
        deletes: deletes.clone(),
        alias,
    };
    let app = Router::new()
        .route("/api/v2/auth/login", post(|| async { "Ok." }))
        .route("/api/v2/app/version", get(|| async { "v5.1.2" }))
        .route("/api/v2/app/webapiVersion", get(|| async { "2.11.4" }))
        .route("/api/v2/app/buildInfo", get(|| async { Json(json!({})) }))
        .route("/api/v2/torrents/info", get(info))
        .route(
            "/api/v2/torrents/trackers",
            get(move || async move { Json(trackers(storage)) }),
        )
        .route("/api/v2/torrents/files", get(|| async { Json(files()) }))
        .route(
            "/api/v2/torrents/properties",
            get(|| async { Json(json!({"is_private":true})) }),
        )
        .route(
            "/api/v2/torrents/webseeds",
            get(|| async { Json(json!([])) }),
        )
        .route(
            "/api/v2/sync/torrentPeers",
            get(|| async { Json(json!({"rid":1,"full_update":true,"peers":{}})) }),
        )
        .route("/api/v2/torrents/delete", post(detach))
        .with_state(server_state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}", listener.local_addr()?);
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let router = TransferRouter::new(ExternalClientsConfig::default());
    router
        .register_qbit_backend(Arc::new(QbittorrentBackend::new(QbittorrentConfig {
            id: Some("home".into()),
            url,
            read_only: true,
            allowed_write_categories: vec!["movies".into()],
            ..Default::default()
        })?))
        .await;
    let observed = deletes.clone();
    let g = GuardianEngine::new(
        GuardianConfig {
            dry_run: false,
            auto_replace_unregistered: !storage,
            exhaustive_client_audit: true,
            orphan_recycle_dir: Some(base.join(".monarr-recycle")),
            ..Default::default()
        },
        vec![old.save_path.clone()],
        db.clone(),
        router,
        EventBus::default(),
    )
    .with_scheduled_write_gate(Some(Arc::new(Permit(
        (scenario == Scenario::Revoked).then(|| db.clone()),
    ))))
    .with_active_reader_check(Arc::new(move |_| {
        scenario == Scenario::Reader && !observed.lock().unwrap().is_empty()
    }));
    if storage {
        use crate::withdrawal_proof::tests::publish_quality;
        use std::os::unix::fs::PermissionsExt;
        publish_quality(&db, &base, false, true).await?;
        let probe = base.join("probe");
        let mut policy: StoragePolicy = serde_json::from_value(json!({"enabled":true,"rules":[{
            "tracker_domain":"tracker.example","min_seed_hours":72.0,"min_ratio":1.0,"mode":"both",
            "protect_below":6
        }]}))
        .unwrap();
        db.set_kv(STORAGE_POLICY_KEY, &json!(policy)).await?;
        assert!(g.storage_pair_eligible(&hash, "old", "new").await?);
        assert!(g
            .recycle_for_720p(&policy, &hash, "old", "new", &probe)
            .await
            .is_err());
        assert!(deletes.lock().unwrap().is_empty());
        policy.rules[0].protect_below = None;
        db.set_kv(STORAGE_POLICY_KEY, &json!(policy)).await?;
        db.with_conn(|c| {
            c.execute(
                "UPDATE transfer_bindings SET hnr_protected=1 WHERE id='old'",
                [],
            )
            .unwrap();
            Ok(())
        })
        .await?;
        let rows = g.seed_inventory(&policy.rules).await?.by_hash(&hash);
        assert!(
            !rows[0].satisfied && rows[0].reason.contains("tracker confirmation"),
            "{rows:?}"
        );
        assert!(!g.storage_pair_eligible(&hash, "old", "new").await?);
        db.upsert_tracker_snatch(&monarr_db::TrackerSnatchRecord {
            tracker_domain: "tracker.example".into(),
            torrent_id: Some("01".into()),
            info_hash: hash.clone(),
            release_title: "old".into(),
            size_bytes: 8,
            release_kind: "movie".into(),
            origin: "test".into(),
            snatched_at: Utc::now() - chrono::Duration::days(5),
            seed_time_secs: 400000,
            uploaded_bytes: 16,
            downloaded_bytes: 8,
            hnr_active: false,
            satisfied: true,
        })
        .await?;
        assert!(g.seed_inventory(&policy.rules).await?.by_hash(&hash)[0].satisfied);
        assert!(g.storage_pair_eligible(&hash, "old", "new").await?);
        assert!(
            !g.recycle_for_720p(&policy, &hash, "old", "new", &probe)
                .await?
        );
        assert!(deletes.lock().unwrap().is_empty());
        for width in [1920, 1280] {
            let script = r#"#!/bin/sh
case "$*" in
*new.mkv) width=WIDTH; height=720 ;;
*) width=1920; height=1080 ;;
esac
echo '{"format":{"duration":"3600.0"},"streams":[{"codec_type":"video","width":'"$width"',"height":'"$height"'},{"codec_type":"audio"}]}'
"#;
            fs::write(&probe, script.replace("WIDTH", &width.to_string()))?;
            fs::set_permissions(&probe, fs::Permissions::from_mode(0o700))?;
            let done = g
                .recycle_for_720p(&policy, &hash, "old", "new", &probe)
                .await;
            if width == 1280 && scenario != Scenario::Storage {
                assert!(done.is_err());
                let receipt = db.get_kv("guardian.withdrawal.v1.old.1").await?.unwrap();
                if scenario == Scenario::Revoked {
                    assert_eq!(receipt["state"], "detach_pending");
                    assert!(deletes.lock().unwrap().is_empty());
                } else {
                    assert_eq!(receipt["state"], "review_after_detach");
                    assert_eq!(deletes.lock().unwrap().len(), 1);
                    assert!(
                        !g.recycle_for_720p(&policy, &hash, "old", "new", &probe)
                            .await?
                    );
                    assert_eq!(deletes.lock().unwrap().len(), 1);
                }
                assert_eq!(StorageEngine::inspect_file(&library)?, identity);
                assert_eq!(StorageEngine::inspect_file(seed)?, identity);
                assert!(!a.exists() && !b.exists());
                assert_eq!(fs::read(base.join("library/new.mkv"))?, b"small");
                server.abort();
                return Ok(());
            }
            assert_eq!(done?, width == 1280);
        }
        let requests = deletes.lock().unwrap().clone();
        assert_eq!(requests.len(), 1);
        let form: BTreeMap<_, _> = url::form_urlencoded::parse(requests[0].as_bytes())
            .into_owned()
            .collect();
        assert_eq!(form["hashes"], hash);
        assert_eq!(form["deleteFiles"], "false");
        check_removed(&db).await?;
        assert_eq!(
            db.get_kv("guardian.withdrawal.v1.old.1").await?.unwrap()["state"],
            "recycled"
        );
        assert_eq!(StorageEngine::inspect_file(&a)?, identity);
        assert_eq!(StorageEngine::inspect_file(&b)?, identity);
        assert!(!library.exists() && !seed.exists());
        assert_eq!(fs::read(base.join("library/new.mkv"))?, b"small");
        let active = db.list_media_files(Some("movie".into())).await?;
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, "new");
        standalone(&g, &base, &probe, &policy).await?;
        assert_eq!(deletes.lock().unwrap().len(), 1);
        server.abort();
        return Ok(());
    }
    g.store()
        .save_kv_timestamps(
            "guardian.unregistered_first_seen",
            &BTreeMap::from([(
                crate::unregistered_first_seen_key("home", &hash),
                Utc::now() - chrono::Duration::hours(2),
            )]),
        )
        .await?;
    g.replace_withdrawals().await?;
    assert!(deletes.lock().unwrap().is_empty());
    assert_eq!(StorageEngine::inspect_file(&library)?, identity);
    // Stand in only for the separate search worker. The replacement itself
    // still has an independent file, publication receipt, inode and digest.
    db.with_conn(|c| {
        let changed = c
            .execute(
                "UPDATE torrent_repair_intents SET state='completed'
            WHERE reason='tracker_withdrawal' AND binding_id='old' AND state='pending'",
                [],
            )
            .unwrap();
        assert_eq!(changed, 1, "the withdrawal must queue a search first");
        Ok(())
    })
    .await?;
    publish(&db, &base, true).await?;
    db.with_conn(|c| {
        c.execute("UPDATE media_files SET superseded=1 WHERE id='old'", [])
            .unwrap();
        Ok(())
    })
    .await?;
    for _ in 0..2 {
        g.replace_withdrawals().await?;
        assert!(deletes.lock().unwrap().is_empty());
        assert!(db.get_kv("guardian.withdrawal.v1.old.1").await?.is_none());
        assert_eq!(StorageEngine::inspect_file(&library)?, identity);
        assert_eq!(StorageEngine::inspect_file(seed)?, identity);
        assert!(!a.exists() && !b.exists());
        assert_eq!(
            fs::read(base.join("library/new.mkv"))?,
            b"larger replacement"
        );
    }
    server.abort();
    Ok(())
}

async fn check_removed(db: &Database) -> Result<()> {
    db.with_conn(|c| {
        let state: String = c
            .query_row(
                "SELECT b.state FROM transfer_bindings b
             JOIN torrent_attempts t ON t.job_id=b.attempt_id
             WHERE b.id='old' AND t.end_reason='removed' AND b.blocklisted=0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(state, "held");
        Ok(())
    })
    .await?;
    Ok(())
}

#[tokio::test]
async fn storage_720p_requires_seed_clearance_and_matching_streams_before_recycling() -> Result<()>
{
    exercise(Scenario::Storage).await
}

#[tokio::test]
async fn withdrawal_search_preserves_seed_without_a_working_tracker() -> Result<()> {
    exercise(Scenario::Normal).await
}

#[tokio::test]
async fn reader_after_detach_keeps_both_originals_and_prevents_retry() -> Result<()> {
    exercise(Scenario::Reader).await
}

#[tokio::test]
async fn sibling_through_symlink_after_detach_keeps_both_originals() -> Result<()> {
    exercise(Scenario::Alias).await
}

#[tokio::test]
async fn late_writer_revocation_stops_detach() -> Result<()> {
    exercise(Scenario::Revoked).await
}

#[test]
fn withdrawals_never_enable_general_pruning_or_override_locks() {
    let mut cfg = GuardianConfig {
        auto_replace_unregistered: true,
        exhaustive_client_audit: true,
        ..Default::default()
    };
    assert!(!cfg.effective_withdrawal_repair());
    cfg.dry_run = false;
    assert!(cfg.effective_withdrawal_repair());
    assert!(cfg.general_cleanup_locked());
    assert!(!cfg.effective_auto_prune());
    for change in [
        (|c: &mut GuardianConfig| c.auto_prune = true) as fn(&mut GuardianConfig),
        |c| c.unregistered_grace_secs = 0,
        |c| c.enforce_hnr = false,
        |c| c.lock_dry_run = true,
        |c| c.default_delete_policy = DeletePolicy::ForceDelete,
        |c| c.exhaustive_client_audit = false,
        |c| c.max_unregistered_per_pass = 0,
    ] {
        let mut c = cfg.clone();
        change(&mut c);
        assert!(!c.effective_withdrawal_repair());
        assert!(!c.effective_auto_prune());
        assert!(c.general_cleanup_locked());
    }
}

#[test]
fn withdrawal_requires_unanimous_positive_tracker_evidence() {
    let tracker = TransferTrackerInfo {
        url: "https://tracker.example/announce".into(),
        tier: Some(0),
        status: "error".into(),
        msg: "Unregistered torrent".into(),
        num_peers: None,
        num_seeds: None,
        num_leeches: None,
        next_announce: None,
        min_announce: None,
    };
    assert!(confirmed("tracker.example", std::slice::from_ref(&tracker)));
    assert!(!confirmed("tracker.example", &[]));
    for (host, state, msg) in [
        ("tracker.example", "working", "Unregistered torrent"),
        ("tracker.example", "error", "Unregistered user"),
        ("tracker.example", "error", "503 Unregistered torrent"),
        ("tracker.example", "error", "Authentication error"),
        ("tracker.example", "error", "Tracker timed out"),
        ("other.example", "error", "Unregistered torrent"),
    ] {
        let mut other = tracker.clone();
        other.url = format!("https://{host}/announce");
        other.status = state.into();
        other.msg = msg.into();
        assert!(!confirmed("tracker.example", &[tracker.clone(), other]));
    }
}

async fn standalone(
    g: &GuardianEngine,
    base: &Path,
    probe: &Path,
    policy: &StoragePolicy,
) -> Result<()> {
    let g = g.clone().with_playback_hold(Arc::new(|| false));
    let db = &g.db;
    let root = base.join("local");
    fs::create_dir(&root)?;
    let dir = root.clone();
    db.with_conn(move |c| {
        c.execute(
            "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
                  VALUES('local','movie','Local',?1,'1','1')",
            [dir.to_str()],
        )
        .unwrap();
        Ok(())
    })
    .await?;
    for (id, quality) in [("old", "1080p"), ("new", "720p")] {
        let path = root.join(format!("{id}.mkv"));
        fs::write(&path, id)?;
        let stat = StorageEngine::inspect_file(&path)?;
        let file = monarr_db::MediaFileEntry {
            id: format!("local-{id}"),
            catalog_item_id: "local".into(),
            path,
            size_bytes: stat.size_bytes,
            dev: stat.dev,
            ino: stat.ino,
            imported_at: Utc::now(),
            score: 0,
            source_info_hash: None,
            quality_label: quality.into(),
        };
        let id = db.insert_media_file(&file).await?;
        db.with_conn(move |c| {
            c.execute(
                "INSERT INTO media_file_details(media_file_id,languages_json,updated_at)
                VALUES(?1,json_array('english'),'1')",
                [id],
            )
            .unwrap();
            Ok(())
        })
        .await?;
    }
    let alias = base.join("alias");
    fs::hard_link(root.join("old.mkv"), &alias)?;
    assert!(!g.local_pair_eligible("local-old", "local-new").await?);
    fs::remove_file(&alias)?;
    for (language, eligible) in [("unknown", false), ("French", false), ("English", true)] {
        db.with_conn(move |c| {
            c.execute("UPDATE media_file_details SET languages_json=json_array(json_object('id',1,'name',?1)) WHERE media_file_id='local-old'", [language]).unwrap();
            Ok(())
        }).await?;
        assert_eq!(
            g.local_pair_eligible("local-old", "local-new").await?,
            eligible
        );
    }
    assert!(
        g.recycle_local_720p(policy, "local-old", "local-new", probe)
            .await?
    );
    assert!(!root.join("old.mkv").exists());
    assert_eq!(fs::read(root.join("new.mkv"))?, b"new");
    assert_eq!(db.list_media_files(Some("local".into())).await?.len(), 1);
    // Exercise the independent cleanup-only path with real files. A legacy
    // standalone file needs positive publication evidence for both revisions.
    let path = root.join("prior.mkv");
    fs::write(&path, b"prior")?;
    let id = StorageEngine::inspect_file(&path)?;
    let prior = monarr_db::MediaFileEntry {
        id: "prior".into(),
        catalog_item_id: "local".into(),
        path: path.clone(),
        size_bytes: id.size_bytes,
        dev: id.dev,
        ino: id.ino,
        imported_at: Utc::now() - chrono::Duration::days(7),
        score: 0,
        source_info_hash: None,
        quality_label: "WEB-1080p".into(),
    };
    db.insert_media_file(&prior).await?;
    db.with_conn(|c| {
        c.execute_batch(
            "INSERT INTO media_file_details(media_file_id,languages_json,updated_at)
            VALUES('prior',json_array('english'),'1');
            UPDATE media_files SET superseded=1 WHERE id='prior';",
        )
        .unwrap();
        Ok(())
    })
    .await?;
    assert!(!g.replaced_local_eligible("prior", "local-new").await?);
    db.with_conn(|c| {
        c.execute_batch("INSERT INTO import_effects(media_file_id,catalog_item_id,kind,revision,imported_at,state,is_upgrade)
            SELECT m.id,m.catalog_item_id,'movie',r.sha256,m.imported_at,'done',m.id='local-new'
            FROM media_files m JOIN media_file_revisions r ON r.media_file_id=m.id WHERE m.id IN ('prior','local-new');").unwrap();
        Ok(())
    }).await?;
    assert!(g.replaced_local_eligible("prior", "local-new").await?);
    assert!(
        !g.reclaim_replaced_local(policy, "prior", "local-new", probe)
            .await?
    );
    let cleanup = StoragePolicy {
        cleanup_replaced: true,
        ..StoragePolicy::default()
    };
    db.set_kv(STORAGE_POLICY_KEY, &json!(cleanup)).await?;
    fs::hard_link(&path, &alias)?;
    assert!(
        !g.reclaim_replaced_local(&cleanup, "prior", "local-new", probe)
            .await?
    );
    fs::remove_file(&alias)?;
    fs::write(&path, b"other")?;
    assert!(
        !g.reclaim_replaced_local(&cleanup, "prior", "local-new", probe)
            .await?
    );
    fs::write(&path, b"prior")?;
    fs::write(root.join("new.mkv"), b"bad")?;
    assert!(
        !g.reclaim_replaced_local(&cleanup, "prior", "local-new", probe)
            .await?
    );
    assert_eq!(fs::read(&path)?, b"prior");
    fs::write(root.join("new.mkv"), b"new")?;
    // Repairing the bytes alone must not clear the persisted identity hold.
    assert!(!g.replaced_local_eligible("prior", "local-new").await?);
    assert!(db.verified_media_file("local-new").await?.is_none());
    assert_eq!(fs::read(&path)?, b"prior");
    // Start the healthy case with a separately reviewed catalog mapping.
    db.with_conn(|c| {
        assert_eq!(
            c.execute(
                "UPDATE media_files SET superseded=0 WHERE id='local-new' AND superseded=2",
                []
            )
            .unwrap(),
            1
        );
        Ok(())
    })
    .await?;
    assert!(db.verified_media_file("local-new").await?.is_some());
    assert!(g.replaced_local_eligible("prior", "local-new").await?);
    assert!(
        g.reclaim_replaced_local(&cleanup, "prior", "local-new", probe)
            .await?
    );
    assert!(!path.exists());
    assert_eq!(fs::read(root.join("new.mkv"))?, b"new");
    assert!(
        !g.reclaim_replaced_local(&cleanup, "prior", "local-new", probe)
            .await?
    );
    Ok(())
}
