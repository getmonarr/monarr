//! Exercise the scheduled path through the production qBittorrent HTTP client.
//! Nothing outside this test's temporary directory and loopback server is used.
#![cfg(unix)]

use super::*;
use crate::withdrawal_proof::tests::{publish, publish_quality};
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
use monarr_scoring::ArrQuality;
use serde_json::Value;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{collections::BTreeMap, fs, sync::Mutex};

#[derive(Clone, Copy, PartialEq)]
enum Removal {
    Recycle,
    Delete,
    DeleteIgnoringBonus,
    PlaybackAfterDetach,
    OptOutAfterStaging,
}

#[derive(Clone, Copy, PartialEq)]
enum Scenario {
    Normal,
    Manual(bool),
    Storage(ArrQuality, ArrQuality, Removal),
    Reader,
    Alias,
    Revoked,
}

struct Permit(Option<Database>, Scenario);
impl ScheduledWriteGate for Permit {
    fn check_write_authority<'a>(
        &'a self,
        action: &'a str,
        _: Option<MediaKind>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>> {
        Box::pin(async move {
            assert!(matches!(action, "guardian_withdrawal" | "library_storage"));
            if let Some(db) = &self.0 {
                if let Some(journal) = db.get_kv("guardian.withdrawal.v1.old.1").await? {
                    if self.1 == Scenario::Revoked {
                        return Err(MonarrError::Policy("writer revoked".into()));
                    }
                    if journal["state"] == "delete_pending" {
                        let mut saved = StoragePolicy::load(db).await?;
                        saved.permanent_delete = false;
                        saved.ignore_bonus_points = false;
                        db.set_kv(STORAGE_POLICY_KEY, &json!(saved)).await?;
                    }
                }
            }
            Ok(())
        })
    }
}

#[derive(Clone)]
struct ClientState {
    torrent: Value,
    seeders: Arc<AtomicUsize>,
    deletes: Arc<Mutex<Vec<String>>>,
    alias: Arc<Mutex<Option<std::path::PathBuf>>>,
}

fn trackers(storage: bool, seeders: usize) -> Value {
    if storage {
        return json!([{"url":"https://tracker.example/announce","status":2,"tier":0,"msg":"","num_seeds":seeders}]);
    }
    json!([{"url":"https://tracker.example/announce","status":4,"tier":0,"msg":"Unregistered torrent"}])
}

fn files() -> Value {
    json!([{"name":"old.mkv","index":0,"size":8,"progress":1.0,"priority":1}])
}

async fn info(State(s): State<ClientState>, uri: Uri) -> Json<Value> {
    let mut row = s.torrent;
    if !s.deletes.lock().unwrap().is_empty() {
        let Some(alias) = s.alias.lock().unwrap().clone() else {
            return Json(json!([]));
        };
        row["hash"] = json!("d".repeat(40));
        row["save_path"] = json!(alias);
        row["content_path"] = json!(alias.join("old.mkv"));
    }
    let query = uri.query().unwrap_or_default();
    let seeders = s.seeders.load(Ordering::SeqCst);
    row["num_complete"] = json!(seeders);
    if query.contains("includeTrackers=true") {
        row["trackers"] = trackers(row["has_tracker_error"] == false, seeders);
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

/// Linux gives a deleted file's inode to the next new file. The standalone files
/// stand for older imports, so create them before a test deletes anything.
fn reserve_standalone(base: &Path) -> Result<()> {
    let dir = base.join("reserved");
    fs::create_dir(&dir)?;
    for name in ["old.mkv", "new.mkv", "prior.mkv"] {
        fs::write(dir.join(name), b"reserved")?;
    }
    Ok(())
}

async fn exercise(scenario: Scenario) -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let base = tmp.path().canonicalize()?;
    reserve_standalone(&base)?;
    let db = Database::open_in_memory()?;
    let old = if let Scenario::Storage(source, ..) = scenario {
        publish_quality(&db, &base, "old", source, false).await?
    } else {
        publish(&db, &base, false).await?
    };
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
    // Interruption scenarios use a healthy tracker. An unregistered tracker
    // cannot prove five other seeders would remain after detachment.
    let storage = scenario != Scenario::Normal;
    let permanent = matches!(
        scenario,
        Scenario::Manual(true)
            | Scenario::Storage(
                _,
                _,
                Removal::Delete
                    | Removal::DeleteIgnoringBonus
                    | Removal::PlaybackAfterDetach
                    | Removal::OptOutAfterStaging
            )
    );
    let seeders = Arc::new(AtomicUsize::new(if permanent { 7 } else { 6 }));
    let alias = Arc::new(Mutex::new(alias));
    let server_state = ClientState {
        seeders: seeders.clone(),
        torrent: json!({
            "hash":hash,"name":"old.mkv","category":"movies","tags":"monarr-old",
            "save_path":old.save_path,"content_path":seed,"progress":1.0,"amount_left":0,
            "size":8,"downloaded":8,"uploaded":16,"ratio":2.0,"state":"stalledUP",
            "added_on":Utc::now().timestamp()-500000,"seeding_time":400000,"private":true,
            "tracker":if storage {"https://tracker.example/announce"} else {""},"has_tracker_error":!storage
        }),
        deletes: deletes.clone(),
        alias: alias.clone(),
    };
    let app = Router::new()
        .route("/api/v2/auth/login", post(|| async { "Ok." }))
        .route("/api/v2/app/version", get(|| async { "v5.1.2" }))
        .route("/api/v2/app/webapiVersion", get(|| async { "2.11.4" }))
        .route("/api/v2/app/buildInfo", get(|| async { Json(json!({})) }))
        .route("/api/v2/torrents/info", get(info))
        .route(
            "/api/v2/torrents/trackers",
            get(move |State(s): State<ClientState>| async move {
                Json(trackers(storage, s.seeders.load(Ordering::SeqCst)))
            }),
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
    let playback = deletes.clone();
    let g = GuardianEngine::new(
        GuardianConfig {
            dry_run: false,
            auto_replace_unregistered: !storage || permanent,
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
        matches!(
            scenario,
            Scenario::Revoked | Scenario::Storage(_, _, Removal::OptOutAfterStaging)
        )
        .then(|| db.clone()),
        scenario,
    ))))
    .with_playback_hold(Arc::new(move || {
        matches!(
            scenario,
            Scenario::Storage(_, _, Removal::PlaybackAfterDetach)
        ) && !playback.lock().unwrap().is_empty()
    }))
    .with_active_reader_check(Arc::new(move |_| {
        scenario == Scenario::Reader && !observed.lock().unwrap().is_empty()
    }));
    if let Scenario::Manual(permanent_delete) = scenario {
        let policy = StoragePolicy {
            enabled: permanent_delete,
            permanent_delete,
            ..StoragePolicy::default()
        };
        db.set_kv(STORAGE_POLICY_KEY, &json!(policy)).await?;
        let px = if permanent_delete { 1080 } else { 720 };
        standalone(&g, &base, &base.join("probe"), &policy, px, &alias, true).await?;
        assert_eq!(StoragePolicy::load(&db).await?, policy);
        assert!(deletes.lock().unwrap().is_empty());
        server.abort();
        return Ok(());
    }
    if storage {
        let (source, kept, removal) = match scenario {
            Scenario::Storage(source, kept, removal) => (source, kept, removal),
            _ => (
                ArrQuality::Webdl1080p,
                ArrQuality::Webdl720p,
                Removal::Recycle,
            ),
        };
        use std::os::unix::fs::PermissionsExt;
        let new = publish_quality(&db, &base, "new", kept, false).await?;
        let kept_identity = StorageEngine::inspect_file(&new.files[0].path)?;
        let target = StorageResolution::try_from(kept.resolution_px()).unwrap();
        let probe = base.join("probe");
        let mut policy: StoragePolicy = serde_json::from_value(json!({"enabled":true,"rules":[{
            "tracker_domain":"tracker.example","min_seed_hours":72.0,"min_ratio":1.0,"mode":"both",
            "protect_below":8
        }]}))
        .unwrap();
        assert_eq!(policy.target_resolution.px(), 720);
        assert!(!policy.permanent_delete);
        policy.permanent_delete = permanent;
        policy.target_resolution = target;
        if permanent {
            let cfg = g.config();
            assert!(cfg.general_cleanup_locked() && !cfg.effective_auto_prune());
            let local_only = StoragePolicy {
                cleanup_replaced: true,
                ..Default::default()
            };
            assert!(!g.storage_recycling_allowed(&local_only));
            assert!(g.replaced_local_cleanup_allowed(&local_only));
            assert!(!g.replaced_local_cleanup_allowed(&policy));
            for change in [
                (|c: &mut GuardianConfig| c.lock_dry_run = true) as fn(&mut GuardianConfig),
                |c| c.dry_run = true,
                |c| c.enforce_hnr = false,
                |c| c.auto_prune = true,
                |c| c.exhaustive_client_audit = false,
                |c| c.automation_enabled = false,
            ] {
                let mut gated = cfg.clone();
                change(&mut gated);
                g.update_config(gated);
                assert!(!g.storage_recycling_allowed(&policy));
                assert!(!g.replaced_local_cleanup_allowed(&local_only));
            }
            g.update_config(cfg);
            let mutations = g.mutation_policy();
            let mut locked = mutations.clone();
            locked.lock_runtime_mutations = true;
            g.set_mutation_policy(locked);
            assert!(!g.replaced_local_cleanup_allowed(&local_only));
            g.set_mutation_policy(mutations);
            assert!(g.storage_recycling_allowed(&policy));
        }
        db.set_kv(STORAGE_POLICY_KEY, &json!(policy)).await?;
        assert!(g.storage_pair_eligible(&hash, "old", "new", target).await?);
        let other =
            StorageResolution::try_from(if target.px() == 720 { 1080 } else { 720 }).unwrap();
        assert!(!g.storage_pair_eligible(&hash, "old", "new", other).await?);
        assert!(g
            .recycle_for_resolution(&policy, &hash, "old", "new", &probe)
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
        assert!(!g.storage_pair_eligible(&hash, "old", "new", target).await?);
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
        assert!(g.storage_pair_eligible(&hash, "old", "new", target).await?);
        assert!(
            !g.recycle_for_resolution(&policy, &hash, "old", "new", &probe)
                .await?
        );
        assert!(deletes.lock().unwrap().is_empty());
        let stream = |height: u32| {
            let width = match height {
                480 => 720,
                720 => 1280,
                1080 => 1920,
                1440 => 2560,
                2160 => 3840,
                _ => 0,
            };
            json!({"format":{"duration":"3600.0"},"streams":[{"codec_type":"video","width":width,"height":height},{"codec_type":"audio"}]})
        };
        let (original_px, target_px) = (source.resolution_px(), target.px());
        for (original, replacement, should_recycle) in [
            (original_px, 1440, false),
            (target_px, target_px, false),
            (0, target_px, false),
            (original_px, target_px, true),
        ] {
            let script = format!(
                r#"#!/bin/sh
case "$*" in
*new.mkv) echo '{}' ;;
*) echo '{}' ;;
esac
"#,
                stream(replacement),
                stream(original)
            );
            fs::write(&probe, script)?;
            fs::set_permissions(&probe, fs::Permissions::from_mode(0o700))?;
            if should_recycle && removal == Removal::DeleteIgnoringBonus {
                check_bonus_override(&g, &mut policy, &hash, &probe).await?;
                assert!(deletes.lock().unwrap().is_empty());
            }
            if should_recycle && permanent {
                // A previously approved destructive policy cannot outlive an opt-out.
                let mut saved = policy.clone();
                saved.permanent_delete = false;
                saved.ignore_bonus_points = false;
                db.set_kv(STORAGE_POLICY_KEY, &json!(saved)).await?;
                assert!(
                    !g.recycle_for_resolution(&policy, &hash, "old", "new", &probe)
                        .await?
                );
                db.set_kv(STORAGE_POLICY_KEY, &json!(policy)).await?;

                // The tracker counts this client. Five total leaves only four others.
                seeders.store(5, Ordering::SeqCst);
                let scarce = g
                    .recycle_for_resolution(&policy, &hash, "old", "new", &probe)
                    .await;
                assert!(matches!(scarce, Ok(false) | Err(MonarrError::Policy(_))));
                assert!(deletes.lock().unwrap().is_empty());
                assert_eq!(StorageEngine::inspect_file(&library)?, identity);
                assert_eq!(StorageEngine::inspect_file(seed)?, identity);
                seeders.store(7, Ordering::SeqCst);
                // Even with enough peers and all tracker goals met, the
                // combined policy cannot detach a currently seeding file.
                let combined = StoragePolicy {
                    cleanup_replaced: true,
                    ..policy.clone()
                };
                db.set_kv(STORAGE_POLICY_KEY, &json!(combined)).await?;
                assert!(matches!(
                    g.recycle_for_resolution(&combined, &hash, "old", "new", &probe)
                        .await,
                    Err(MonarrError::Policy(_))
                ));
                assert!(deletes.lock().unwrap().is_empty());
                assert_eq!(StorageEngine::inspect_file(seed)?, identity);
                db.set_kv(STORAGE_POLICY_KEY, &json!(policy)).await?;
            }
            let result = g
                .recycle_for_resolution(&policy, &hash, "old", "new", &probe)
                .await;
            if should_recycle && !matches!(scenario, Scenario::Storage(..)) {
                assert!(result.is_err());
                let receipt = db.get_kv("guardian.withdrawal.v1.old.1").await?.unwrap();
                if scenario == Scenario::Revoked {
                    assert_eq!(receipt["state"], "detach_pending");
                    assert!(deletes.lock().unwrap().is_empty());
                } else {
                    assert_eq!(receipt["state"], "review_after_detach");
                    assert_eq!(deletes.lock().unwrap().len(), 1);
                    assert!(
                        !g.recycle_for_resolution(&policy, &hash, "old", "new", &probe)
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
            if should_recycle
                && matches!(
                    removal,
                    Removal::PlaybackAfterDetach | Removal::OptOutAfterStaging
                )
            {
                assert!(result.is_err());
            } else {
                assert_eq!(result?, should_recycle);
            }
        }
        let requests = deletes.lock().unwrap().clone();
        assert_eq!(requests.len(), 1);
        let form: BTreeMap<_, _> = url::form_urlencoded::parse(requests[0].as_bytes())
            .into_owned()
            .collect();
        assert_eq!(form["hashes"], hash);
        assert_eq!(form["deleteFiles"], "false");
        check_removed(&db).await?;
        let receipt = db.get_kv("guardian.withdrawal.v1.old.1").await?.unwrap();
        assert_eq!(receipt["target_resolution"], target_px);
        assert_eq!(receipt["logical_removed_bytes"], receipt["freed_bytes"]);
        assert_eq!(receipt.get("physical_reclaimed_bytes"), Some(&Value::Null));
        assert_eq!(
            StorageEngine::inspect_file(&new.files[0].path)?,
            kept_identity
        );
        assert_eq!(
            StorageEngine::inspect_file(&base.join("library/new.mkv"))?,
            kept_identity
        );
        match removal {
            Removal::OptOutAfterStaging => {
                assert!(!StoragePolicy::load(&db).await?.permanent_delete);
                assert_eq!(receipt["state"], "review_after_staging");
                assert_eq!(receipt["freed_bytes"], 0);
                assert_eq!(StorageEngine::inspect_file(&a)?, identity);
                assert_eq!(StorageEngine::inspect_file(&b)?, identity);
                server.abort();
                return Ok(());
            }
            Removal::PlaybackAfterDetach => {
                assert_eq!(receipt["state"], "review_after_detach");
                assert_eq!(StorageEngine::inspect_file(&library)?, identity);
                assert_eq!(StorageEngine::inspect_file(seed)?, identity);
                assert!(!a.exists() && !b.exists());
                server.abort();
                return Ok(());
            }
            Removal::Delete | Removal::DeleteIgnoringBonus => {
                assert_eq!(receipt["state"], "deleted");
                // The two hardlinks represent one logical removal.
                assert_eq!(receipt["freed_bytes"], identity.size_bytes);
                assert!(!a.exists() && !b.exists());
            }
            Removal::Recycle => {
                assert_eq!(receipt["state"], "recycled");
                assert_eq!(StorageEngine::inspect_file(&a)?, identity);
                assert_eq!(StorageEngine::inspect_file(&b)?, identity);
            }
        }
        assert!(!library.exists() && !seed.exists());
        assert_eq!(
            fs::read_to_string(base.join("library/new.mkv"))?,
            if target_px == 720 {
                "small"
            } else {
                "larger replacement"
            }
        );
        let active = db.list_media_files(Some("movie".into())).await?;
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].id, "new");
        standalone(&g, &base, &probe, &policy, original_px, &alias, false).await?;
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

// Start with a valid pair and a healthy seed. The normal Guardian policy
// keeps this torrent even when storage has separate permission to retire it.
async fn check_bonus_override(
    g: &GuardianEngine,
    policy: &mut StoragePolicy,
    hash: &str,
    probe: &Path,
) -> Result<()> {
    let mut cfg = g.config();
    cfg.tracker_rules = ["tracker.example", "broadcasthe.net"]
        .map(|host| monarr_core::config::TrackerGuardianRule {
            tracker_domain: host.into(),
            min_seed_hours: 1.,
            min_ratio: 1.,
            max_seed_days: None,
            bonus_point_keep: true,
            delete_policy: None,
            categories: vec![],
        })
        .to_vec();
    g.update_config(cfg.clone());
    let client = g.transfers.qbit_backends().await.remove(0);
    let t = client.inspect_transfer(hash).await?.info;
    assert!(!policy.ignore_bonus_points);
    assert!(g.storage_decision(&t, policy).is_err());
    let protected_policy = policy.clone();
    policy.ignore_bonus_points = true;
    assert!(g.storage_decision(&t, policy).is_ok());
    let mut limited = cfg.clone();
    limited.tracker_rules[0].max_seed_days = Some(10.);
    g.update_config(limited);
    assert!(g.storage_decision(&t, policy).is_err());
    let mut aged = t.clone();
    aged.seed_time_secs = 10 * 86400;
    assert!(g.storage_decision(&aged, policy).is_ok());
    g.update_config(cfg.clone());
    let mut recycle = policy.clone();
    recycle.permanent_delete = false;
    assert!(g.storage_decision(&t, &recycle).is_err());
    let mut protected = t.clone();
    protected.category = Some("cross-seed".into());
    assert!(g.storage_decision(&protected, policy).is_err());

    // A BTN alias keeps the pack's immutable time requirement at low ratio,
    // even though the configured tracker minimum is only an hour.
    let mut pack = t.clone();
    pack.tracker_domain = Some("tracker.landof.tv".into());
    pack.name = "Series.S01.Complete".into();
    pack.seed_time_secs = 2 * 3600;
    pack.ratio = 0.1;
    assert!(g.storage_decision(&pack, policy).is_err());
    pack.seed_time_secs = 120 * 3600;
    assert!(g.storage_decision(&pack, policy).is_ok());

    // The first audit persists the tracker rules. Final detach and staging
    // checks reload them from the database, where they override the config.
    assert!(g
        .recycle_for_resolution(&protected_policy, hash, "old", "new", probe)
        .await
        .is_err());
    policy.minimum_other_seeders = 7;
    g.db.set_kv(STORAGE_POLICY_KEY, &json!(policy)).await?;
    assert!(g
        .recycle_for_resolution(policy, hash, "old", "new", probe)
        .await
        .is_err());
    policy.minimum_other_seeders = 6;
    g.db.set_kv(STORAGE_POLICY_KEY, &json!(policy)).await?;
    assert!(g
        .inspect_storage_seed(client.as_ref(), hash, policy)
        .await
        .is_ok());
    assert!(g.storage_decision(&t, policy).is_ok());
    let (decision, _, _) = g.evaluate_transfer_decision(&t, Utc::now());
    assert!(decision.facts.tracker_rule.unwrap().bonus_point_keep);
    assert!(!decision.permissions.detach.is_known_safe());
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
async fn storage_requires_seed_clearance_and_matching_streams_before_recycling() -> Result<()> {
    use ArrQuality::{Webdl1080p, Webdl2160p, Webdl480p, Webdl720p};
    for (source, kept) in [
        (Webdl1080p, Webdl720p),
        (Webdl480p, Webdl1080p),
        (Webdl720p, Webdl2160p),
    ] {
        exercise(Scenario::Storage(source, kept, Removal::Recycle)).await?;
    }
    Ok(())
}

#[tokio::test]
async fn storage_permanent_delete_clears_verified_hardlinks_and_local_original() -> Result<()> {
    exercise(Scenario::Storage(
        ArrQuality::Webdl1080p,
        ArrQuality::Webdl720p,
        Removal::Delete,
    ))
    .await
}

#[tokio::test]
async fn storage_permanent_delete_can_waive_only_tracker_bonus_retention() -> Result<()> {
    exercise(Scenario::Storage(
        ArrQuality::Webdl1080p,
        ArrQuality::Webdl720p,
        Removal::DeleteIgnoringBonus,
    ))
    .await
}

#[tokio::test]
async fn storage_permanent_delete_honors_opt_out_after_staging() -> Result<()> {
    exercise(Scenario::Storage(
        ArrQuality::Webdl1080p,
        ArrQuality::Webdl720p,
        Removal::OptOutAfterStaging,
    ))
    .await
}

#[tokio::test]
async fn storage_permanent_delete_stops_if_playback_starts_after_detach() -> Result<()> {
    exercise(Scenario::Storage(
        ArrQuality::Webdl720p,
        ArrQuality::Webdl2160p,
        Removal::PlaybackAfterDetach,
    ))
    .await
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
    original_px: u32,
    client_alias: &Mutex<Option<std::path::PathBuf>>,
    manual: bool,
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
    for (id, quality) in [("old", original_px), ("new", policy.target_resolution.px())] {
        let path = root.join(format!("{id}.mkv"));
        fs::rename(base.join(format!("reserved/{id}.mkv")), &path)?;
        fs::write(
            &path,
            if manual && original_px == policy.target_resolution.px() {
                "new"
            } else {
                id
            },
        )?;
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
            quality_label: format!("{quality}p"),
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
    // A matching active pair without a hash cannot prove local origin.
    assert!(!g.local_pair_eligible("local-old", "local-new").await?);
    assert!(
        !g.recycle_local_resolution(policy, "local-old", "local-new", probe)
            .await?
    );
    assert!(g
        .local_duplicate_review("local-old", "local-new")
        .await?
        .is_none());
    assert_eq!(
        fs::read(root.join("old.mkv"))?,
        if manual && original_px == policy.target_resolution.px() {
            b"new"
        } else {
            b"old"
        }
    );
    db.with_conn(|c| {
        c.execute_batch("INSERT INTO import_effects(media_file_id,catalog_item_id,kind,revision,imported_at,state)
            SELECT m.id,m.catalog_item_id,'movie',r.sha256,m.imported_at,'done'
            FROM media_files m JOIN media_file_revisions r ON r.media_file_id=m.id WHERE m.id='local-old';").unwrap();
        Ok(())
    }).await?;
    assert!(g.local_pair_eligible("local-old", "local-new").await?);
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
    let original = StorageEngine::inspect_file(&root.join("old.mkv"))?;
    let kept = StorageEngine::inspect_file(&root.join("new.mkv"))?;
    if manual {
        return manual_round_trip(&g, policy, &root, probe, original_px).await;
    }
    if policy.permanent_delete {
        let mut saved = policy.clone();
        saved.permanent_delete = false;
        saved.ignore_bonus_points = false;
        db.set_kv(STORAGE_POLICY_KEY, &json!(saved)).await?;
        assert!(
            !g.recycle_local_resolution(policy, "local-old", "local-new", probe)
                .await?
        );
        db.set_kv(STORAGE_POLICY_KEY, &json!(policy)).await?;
        assert!(
            !g.recycle_local_resolution(policy, "local-old", "local-new", &base.join("no-probe"))
                .await?
        );
        assert_eq!(
            StorageEngine::inspect_file(&root.join("old.mkv"))?,
            original
        );
    }
    assert!(
        g.recycle_local_resolution(policy, "local-old", "local-new", probe)
            .await?
    );
    assert!(!root.join("old.mkv").exists());
    assert_eq!(fs::read(root.join("new.mkv"))?, b"new");
    assert_eq!(StorageEngine::inspect_file(&root.join("new.mkv"))?, kept);
    let key = db.with_conn(|conn| {
        conn.query_row("SELECT key FROM kv_settings WHERE key LIKE 'library.storage.recycle.v1.%' AND json_extract(value_json,'$.old')='local-old'", [], |row| row.get::<_,String>(0))
            .map_err(|e| MonarrError::Database(e.to_string()))
    }).await?;
    let receipt = db.get_kv(&key).await?.unwrap();
    assert_eq!(receipt["logical_removed_bytes"], receipt["freed_bytes"]);
    assert_eq!(receipt.get("physical_reclaimed_bytes"), Some(&Value::Null));
    let staged = Path::new(receipt["destination"].as_str().unwrap());
    assert!(g.delete_duplicate_review("local-old").await?.is_none());
    if policy.permanent_delete {
        assert_eq!(receipt["state"], "deleted");
        assert_eq!(receipt["freed_bytes"], original.size_bytes);
        assert!(!staged.exists());
    } else {
        assert_eq!(receipt["state"], "recycled");
        assert_eq!(StorageEngine::inspect_file(staged)?, original);
    }
    assert_eq!(db.list_media_files(Some("local".into())).await?.len(), 1);
    // Exercise the independent cleanup-only path with real files. A legacy
    // standalone file needs positive publication evidence for both revisions.
    let path = root.join("prior.mkv");
    fs::rename(base.join("reserved/prior.mkv"), &path)?;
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
    // Exercise both the combined production policy and cleanup without a
    // resolution search. Withdrawal mode never grants permission by itself.
    let cleanup = StoragePolicy {
        cleanup_replaced: true,
        ..if policy.permanent_delete {
            policy.clone()
        } else {
            StoragePolicy::default()
        }
    };
    assert!(g.replaced_local_cleanup_allowed(&cleanup));
    assert!(
        !g.reclaim_replaced_local(&cleanup, "prior", "local-new", probe)
            .await?
    );
    db.set_kv(STORAGE_POLICY_KEY, &json!(cleanup)).await?;
    if policy.permanent_delete {
        // Notification delivery may be disabled on successful imports.
        // Only known terminal reasons satisfy the publication checks.
        for (reason, eligible) in [("unknown", false), ("email_disabled", true)] {
            db.with_conn(move |c| {
                c.execute("UPDATE import_effects SET state='suppressed',reason=?1 WHERE media_file_id='prior'", [reason]).unwrap();
                c.execute("UPDATE import_effects SET state='suppressed',reason='no_matching_channel' WHERE media_file_id='local-new'", []).unwrap();
                Ok(())
            }).await?;
            assert_eq!(
                g.replaced_local_eligible("prior", "local-new").await?,
                eligible
            );
        }
    }
    let playing = g.clone().with_playback_hold(Arc::new(|| true));
    assert!(
        !playing
            .reclaim_replaced_local(&cleanup, "prior", "local-new", probe)
            .await?
    );
    // A transfer reference disqualifies a standalone original even when it
    // currently has a single link and no client is reporting that transfer.
    db.with_conn(|c| {
        c.execute(
            "UPDATE media_files SET source_info_hash=?1 WHERE id='prior'",
            ["a".repeat(40)],
        )
        .unwrap();
        Ok(())
    })
    .await?;
    assert!(
        !g.reclaim_replaced_local(&cleanup, "prior", "local-new", probe)
            .await?
    );
    db.with_conn(|c| {
        c.execute_batch(
            "UPDATE media_files SET source_info_hash=NULL WHERE id='prior';
            UPDATE import_effects SET hardlinked=1 WHERE media_file_id='prior';",
        )
        .unwrap();
        Ok(())
    })
    .await?;
    assert!(!g.replaced_local_eligible("prior", "local-new").await?);
    db.with_conn(|c| {
        c.execute(
            "UPDATE import_effects SET hardlinked=0 WHERE media_file_id='prior'",
            [],
        )
        .unwrap();
        Ok(())
    })
    .await?;
    // A different hash via a symlink can be visible only in the live client.
    let other_mount = base.join("local-client");
    fs::create_dir(&other_mount)?;
    std::os::unix::fs::symlink(&path, other_mount.join("old.mkv"))?;
    *client_alias.lock().unwrap() = Some(other_mount.clone());
    assert!(g.replaced_local_eligible("prior", "local-new").await?);
    assert!(matches!(
        g.reclaim_replaced_local(&cleanup, "prior", "local-new", probe)
            .await,
        Err(MonarrError::Policy(_))
    ));
    assert_eq!(fs::read(other_mount.join("old.mkv"))?, b"prior");
    *client_alias.lock().unwrap() = None;
    fs::remove_file(other_mount.join("old.mkv"))?;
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
    let reclaimed: u64 = db.with_conn(|c| {
        c.query_row("SELECT json_extract(value_json,'$.freed_bytes') FROM kv_settings
          WHERE key LIKE 'library.storage.obsolete.v1.%' AND json_extract(value_json,'$.old')='prior'
            AND json_extract(value_json,'$.state')='reclaimed'", [], |r| r.get(0))
            .map_err(|e| MonarrError::Database(e.to_string()))
    }).await?;
    assert_eq!(reclaimed, id.size_bytes);
    assert_eq!(fs::read(root.join("new.mkv"))?, b"new");
    assert!(
        !g.reclaim_replaced_local(&cleanup, "prior", "local-new", probe)
            .await?
    );
    Ok(())
}

#[tokio::test]
async fn episode_preference_verifies_streams_revisions_and_reader_without_retiring_files(
) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().canonicalize()?;
    let probe = root.join("probe");
    let db = Database::open_in_memory()?;
    let dir = root.clone();
    db.with_conn(move |c|{
        c.execute("INSERT INTO catalog_items(id,kind,title,root_path,status,created_at,updated_at)
            VALUES('series','tv','Example',?1,'available','1','1')",[dir.to_str()]).unwrap();
        c.execute_batch("INSERT INTO catalog_nodes(id,catalog_item_id,node_kind,index_number,
            secondary_index,title,status,domain_meta_json,created_at,updated_at)
            VALUES('ep1','series','episode',1,1,'One','available',json_object('episode_file_id','prior'),'1','1')").unwrap();
        Ok(())
    }).await?;
    let filename = |name: &str| {
        root.join(format!(
            "Example.S01E01.One.{}.mkv",
            if name == "prior" { "1080p" } else { "720p" }
        ))
    };
    for (id, label) in [("prior", "1080p"), ("new", "720p")] {
        let path = filename(id);
        fs::write(&path, id)?;
        fs::hard_link(&path, root.join(format!("{id}.seed")))?;
        let st = StorageEngine::inspect_file(&path)?;
        db.insert_media_file(&monarr_db::MediaFileEntry {
            id: id.into(),
            catalog_item_id: "series".into(),
            quality_label: label.into(),
            imported_at: Utc::now(),
            score: 0,
            path,
            size_bytes: st.size_bytes,
            dev: st.dev,
            ino: st.ino,
            source_info_hash: None,
        })
        .await?;
    }
    db.with_conn(|c| {
        c.execute_batch(
            "INSERT INTO media_file_details(media_file_id,node_ids_json,languages_json,updated_at)
            VALUES('prior',json_array('ep1'),json_array(json_object('id',1,'name','English')),'1'),
            ('new',json_array('ep1'),json_array('english'),'1');",
        )
        .unwrap();
        Ok(())
    })
    .await?;
    let policy = StoragePolicy {
        enabled: true,
        cleanup_replaced: true,
        permanent_delete: true,
        ..Default::default()
    };
    db.set_kv(STORAGE_POLICY_KEY, &json!(policy)).await?;
    let guardian = GuardianEngine::new(
        GuardianConfig {
            dry_run: false,
            auto_replace_unregistered: true,
            exhaustive_client_audit: true,
            ..Default::default()
        },
        vec![],
        db.clone(),
        TransferRouter::new(ExternalClientsConfig::default()),
        EventBus::default(),
    )
    .with_scheduled_write_gate(Some(Arc::new(Permit(None, Scenario::Normal))));
    let prefer =
        |guard| guardian.prefer_episode_replacement(&policy, "ep1", "prior", "new", &probe, guard);
    let idle = || Arc::new(|| false) as Arc<dyn Fn() -> bool + Send + Sync>;
    let set_stream = |duration, language: &str| -> Result<()> {
        let report = |height, seconds: i32, lang: &str| {
            json!({
                "format":{"duration":seconds.to_string()},
                "streams":[{"codec_type":"video","height":height,"width":height*16/9},
                    {"codec_type":"audio","tags":{"language":lang}}]
            })
        };
        fs::write(
            &probe,
            format!(
                "#!/bin/sh\ncase \"$*\" in\n*720p.mkv) echo '{}' ;;\n*) echo '{}' ;;\nesac\n",
                report(720, duration, language),
                report(1080, 3600, "eng")
            ),
        )?;
        fs::set_permissions(&probe, fs::Permissions::from_mode(0o700))?;
        Ok(())
    };
    set_stream(3519, "eng")?;
    assert!(!prefer(idle()).await?);
    set_stream(3600, "rus")?;
    assert!(!prefer(idle()).await?);
    set_stream(3597, "und")?;
    assert!(!prefer(Arc::new(|| true)).await?);
    let new = filename("new");
    fs::write(&new, b"bad")?;
    assert!(!prefer(idle()).await?);
    fs::write(&new, b"new")?;
    assert!(prefer(idle()).await?);
    assert!(!prefer(idle()).await?);
    assert_eq!(db.list_media_files(Some("series".into())).await?.len(), 2);
    for name in ["prior", "new"] {
        let file = filename(name);
        assert_eq!(fs::read(&file)?, name.as_bytes());
        assert_eq!(StorageEngine::inspect_file(&file)?.nlink, 2);
    }
    Ok(())
}

#[tokio::test]
async fn manual_duplicates_support_identical_files_without_enabling_automation() -> Result<()> {
    exercise(Scenario::Manual(false)).await
}

#[tokio::test]
async fn manual_duplicates_override_permanent_removal_and_protect_undo() -> Result<()> {
    exercise(Scenario::Manual(true)).await
}

async fn manual_round_trip(
    g: &GuardianEngine,
    policy: &StoragePolicy,
    root: &Path,
    probe: &Path,
    px: u32,
) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let db = &g.db;
    let old = root.join("old.mkv");
    let new = root.join("new.mkv");
    let bytes = fs::read(&old)?;
    let key = "library.duplicates.v1.local-old";
    let review = || g.local_duplicate_review("local-old", "local-new");
    let before = review().await?.unwrap();
    assert!(db.get_kv(key).await?.is_none());
    let sidecar = root.join("old.en.srt");
    fs::write(&sidecar, b"subtitle")?;
    assert!(review().await?.is_none());
    fs::remove_file(&sidecar)?;
    db.with_conn(|conn| {
        conn.execute(
            "UPDATE media_files SET source_info_hash='held' WHERE id='local-old'",
            [],
        )
        .unwrap();
        Ok(())
    })
    .await?;
    assert!(review().await?.is_none());
    db.with_conn(|conn| {
        conn.execute(
            "UPDATE media_files SET source_info_hash=NULL WHERE id='local-old'",
            [],
        )
        .unwrap();
        conn.execute(
            "UPDATE media_file_details SET updated_at='2' WHERE media_file_id='local-new'",
            [],
        )
        .unwrap();
        Ok(())
    })
    .await?;
    let token = review().await?.unwrap();
    assert_ne!(token, before);
    let stage = |expected: String| async move {
        g.recycle_duplicate(policy, "local-old", "local-new", probe, &expected)
            .await
    };
    let write_probe = |extras: &str| -> Result<()> {
        let video = |px: u32| {
            format!(
                r#"{{"codec_type":"video","width":{},"height":{px}}},{{"codec_type":"audio"}}"#,
                if px == 720 { 1280 } else { 1920 }
            )
        };
        fs::write(
            probe,
            format!(
                r#"#!/bin/sh
case "$*" in
*new.mkv) echo '{{"format":{{"duration":"3600"}},"streams":[{}]}}' ;;
*) echo '{{"format":{{"duration":"3600"}},"streams":[{}{extras}]}}' ;;
esac
"#,
                video(720),
                video(px)
            ),
        )?;
        fs::set_permissions(probe, fs::Permissions::from_mode(0o700))?;
        Ok(())
    };
    write_probe(r#",{"codec_type":"subtitle","tags":{"language":"eng"}}"#)?;
    assert!(!stage(token.clone()).await?);
    write_probe("")?;
    assert!(!stage(before).await?);
    assert!(db.get_kv(key).await?.is_none());
    assert!(stage(token.clone()).await?);
    assert!(!old.exists());
    assert_eq!(fs::read(&new)?, b"new");
    assert_eq!(db.list_media_files(Some("local".into())).await?.len(), 1);
    let receipt = db.get_kv(key).await?.unwrap();
    assert_eq!(receipt["state"], "recycled");
    assert_eq!(receipt["permanent_delete"], false);
    assert_eq!(receipt["freed_bytes"], 0);
    let staged = Path::new(receipt["destination"].as_str().unwrap());
    assert_eq!(fs::read(staged)?, bytes);
    let delete_review = || g.delete_duplicate_review("local-old");
    let delete = |digest: String| async move {
        g.delete_duplicate(policy, "local-old", probe, &digest)
            .await
    };
    let (keeper, first_delete) = delete_review().await?.unwrap();
    assert_eq!(keeper, "local-new");
    let restore = g.restore_duplicate_review("local-old").await?.unwrap();
    assert!(!delete(restore.clone()).await?);
    assert!(
        !g.restore_duplicate(policy, "local-old", &first_delete)
            .await?
    );
    assert!(
        !g.clone()
            .with_playback_hold(Arc::new(|| true))
            .delete_duplicate(policy, "local-old", probe, &first_delete)
            .await?
    );
    fs::write(&sidecar, "subtitle")?;
    assert!(delete_review().await?.is_none());
    fs::remove_file(&sidecar)?;
    fs::hard_link(staged, &sidecar)?;
    assert!(!delete(first_delete.clone()).await?);
    fs::remove_file(&sidecar)?;
    // A changed file can retain both size and mtime. Check the bytes against
    // the original move before even writing a deletion intent.
    for path in [new.as_path(), staged] {
        let original = fs::read(path)?;
        let mtime = fs::metadata(path)?.modified()?;
        fs::write(path, b"bad")?;
        fs::File::options()
            .write(true)
            .open(path)?
            .set_modified(mtime)?;
        assert!(delete_review().await?.is_some());
        assert!(!delete(first_delete.clone()).await?);
        assert_eq!(fs::read(path)?, b"bad");
        fs::write(path, original)?;
        fs::File::options()
            .write(true)
            .open(path)?
            .set_modified(mtime)?;
    }
    write_probe(r#",{"codec_type":"subtitle","tags":{"language":"eng"}}"#)?;
    assert!(!delete(first_delete.clone()).await?);
    write_probe("")?;
    assert_eq!(db.get_kv(key).await?.unwrap(), receipt);
    fs::write(&old, b"new owner")?;
    assert!(!g.restore_duplicate(policy, "local-old", &restore).await?);
    assert!(!delete(first_delete.clone()).await?);
    assert_eq!(fs::read(&old)?, b"new owner");
    fs::remove_file(&old)?;
    // Old journals and interrupted deletion attempts can be restored, never
    // deleted. A fresh move requires an independent confirmation.
    let mut interrupted = receipt.clone();
    if policy.permanent_delete {
        interrupted["state"] = json!("delete_pending");
    } else {
        interrupted.as_object_mut().unwrap().remove("keeper");
    }
    db.set_kv(key, &interrupted).await?;
    assert!(delete_review().await?.is_none());
    assert!(!delete(first_delete.clone()).await?);
    let restore = g.restore_duplicate_review("local-old").await?.unwrap();
    assert!(g.restore_duplicate(policy, "local-old", &restore).await?);
    assert!(!staged.exists());
    assert_eq!(fs::read(&old)?, bytes);
    assert!(db.verified_media_file("local-old").await?.is_some());
    assert_eq!(db.list_media_files(Some("local".into())).await?.len(), 2);
    assert_eq!(db.get_kv(key).await?.unwrap()["state"], "restored");
    assert!(g.restore_duplicate_review("local-old").await?.is_none());
    assert!(!g.local_pair_eligible("local-old", "local-new").await?);
    assert!(
        !g.recycle_local_resolution(policy, "local-old", "local-new", probe)
            .await?
    );
    assert!(!stage(token).await?);
    assert!(delete_review().await?.is_none());
    assert!(stage(review().await?.unwrap()).await?);
    let (_, fresh) = delete_review().await?.unwrap();
    assert_ne!(fresh, first_delete);
    assert!(!delete(first_delete).await?);
    let keeper = StorageEngine::inspect_file(&new)?;
    assert!(delete(fresh.clone()).await?);
    let completed = db.get_kv(key).await?.unwrap();
    assert_eq!(completed["state"], "deleted");
    assert_eq!(completed["freed_bytes"], bytes.len());
    assert_eq!(completed["permanent_delete"], true);
    assert!(!old.exists() && !staged.exists());
    assert_eq!(fs::read(&new)?, b"new");
    assert_eq!(StorageEngine::inspect_file(&new)?, keeper);
    assert!(db.verified_media_file("local-new").await?.is_some());
    assert!(delete_review().await?.is_none());
    assert!(!delete(fresh).await?);
    assert!(g.restore_duplicate_review("local-old").await?.is_none());
    Ok(())
}
