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
            assert_eq!(action, "guardian_withdrawal");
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

fn trackers() -> Value {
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
        row["trackers"] = trackers();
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
    let server_state = ClientState {
        torrent: json!({
            "hash":hash,"name":"old.mkv","category":"movies","tags":"monarr-old",
            "save_path":old.save_path,"content_path":seed,"progress":1.0,"amount_left":0,
            "size":8,"downloaded":8,"uploaded":16,"ratio":2.0,"state":"stalledUP",
            "added_on":Utc::now().timestamp()-500000,"seeding_time":400000,"private":true,
            "tracker":"","has_tracker_error":true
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
            get(|| async { Json(trackers()) }),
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
            auto_replace_unregistered: true,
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
    let result = g.replace_withdrawals().await;
    if scenario == Scenario::Revoked {
        assert!(result.is_err());
        assert!(db.get_kv("guardian.withdrawal.v1.old.1").await?.is_some());
        assert!(deletes.lock().unwrap().is_empty());
        assert_eq!(StorageEngine::inspect_file(seed)?, identity);
        assert_eq!(StorageEngine::inspect_file(&library)?, identity);
        server.abort();
        return Ok(());
    }
    if scenario == Scenario::Normal {
        result?;
    } else {
        assert!(result.is_err());
    }
    let requests = deletes.lock().unwrap().clone();
    assert_eq!(requests.len(), 1);
    let form: BTreeMap<_, _> = url::form_urlencoded::parse(requests[0].as_bytes())
        .into_owned()
        .collect();
    assert_eq!(form["hashes"], hash);
    assert_eq!(form["deleteFiles"], "false");
    let receipt = db.get_kv("guardian.withdrawal.v1.old.1").await?.unwrap();
    if scenario != Scenario::Normal {
        assert_eq!(receipt["state"], "review_after_detach");
        assert_eq!(StorageEngine::inspect_file(&library)?, identity);
        assert_eq!(StorageEngine::inspect_file(seed)?, identity);
        assert!(!a.exists() && !b.exists());
    } else {
        assert_eq!(receipt["state"], "recycled");
        assert_eq!(StorageEngine::inspect_file(&a)?, identity);
        assert_eq!(StorageEngine::inspect_file(&b)?, identity);
        assert!(!library.exists() && !seed.exists());
    }
    assert_eq!(
        fs::read(base.join("library/new.mkv"))?,
        b"larger replacement"
    );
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
    g.replace_withdrawals().await?;
    assert_eq!(deletes.lock().unwrap().len(), 1);
    server.abort();
    Ok(())
}

#[tokio::test]
async fn queues_then_recycles_only_the_detached_seed() -> Result<()> {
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
