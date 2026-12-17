#![cfg(unix)]

use crate::UsenetEngine;
use monarr_core::{
    config::{
        NzbgetExportConfig, UsenetCompatConfig, UsenetConfig,
        UsenetQueueDriver::{Nzbget, Sabnzbd},
        WebConfig,
    },
    AddTransferRequest, TransferBackend, TransferSource, UsenetQueueCommand as Command,
};
use monarr_db::Database;
use serde_json::{json, Value};
use std::{os::unix::fs::PermissionsExt, sync::Arc};
use tokio::sync::RwLock;

const TITLE: &str = "Noche.S01E01";
const DRONE: &str = "0123456789abcdef0123456789abcdef";
const VERSION: &str = concat!("2026.12-Monarr-", env!("CARGO_PKG_VERSION"));
const LEGACY: &str = concat!("Monarr ", env!("CARGO_PKG_VERSION"));
const NZB: &[u8] = br#"<nzb><file subject="private-subject"><segments><segment bytes="10" number="1">clip@test.invalid</segment></segments></file></nzb>"#;

struct Fixture {
    root: tempfile::TempDir,
    web: Arc<RwLock<WebConfig>>,
    scope: UsenetCompatConfig,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().canonicalize().unwrap().join("export");
        std::fs::create_dir(&directory).unwrap();
        std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        let scope = UsenetCompatConfig {
            enabled: true,
            writable: true,
            api_key: Some("fixture".into()),
            categories: vec!["tv".into()],
            verified_handoff: false,
            nzbget_export: Some(NzbgetExportConfig {
                directory,
                client_root: "/imports".into(),
            }),
            sabnzbd_export: None,
        };
        let web = Arc::new(RwLock::new(WebConfig {
            usenet_compat: scope.clone(),
            ..Default::default()
        }));
        Self { root, web, scope }
    }

    fn new_sab() -> Self {
        let mut fixture = Self::new();
        fixture.scope.sabnzbd_export = fixture.scope.nzbget_export.take();
        *fixture.web.try_write().unwrap() = WebConfig {
            usenet_compat: fixture.scope.clone(),
            ..Default::default()
        };
        fixture
    }

    fn open(&self) -> UsenetEngine {
        self.open_with_servers(vec![])
    }

    fn open_with_servers(
        &self,
        servers: Vec<monarr_core::config::NntpServerConfig>,
    ) -> UsenetEngine {
        let root = self.root.path().canonicalize().unwrap();
        let cfg = UsenetConfig {
            servers,
            download_dir: root.join("downloads"),
            ..Default::default()
        };
        UsenetEngine::new_with_db(cfg, Database::open(&root.join("test.sqlite")).unwrap())
            .with_consumer_scope(Arc::downgrade(&self.web))
    }
}

fn append(bytes: &[u8], title: &str, drone: &str) -> Command {
    Command::AppendNzbget {
        bytes: bytes.to_vec(),
        category: "tv".into(),
        priority: 0,
        paused: true,
        title: title.into(),
        drone: drone.into(),
    }
}

fn list() -> Command {
    Command::List {
        history: false,
        start: 0,
        limit: 100,
        filters: Default::default(),
    }
}

async fn rpc(engine: &UsenetEngine, scope: &UsenetCompatConfig, command: Command) -> Value {
    engine.queue_command(Nzbget, command, scope).await.unwrap()["result"].take()
}

fn append_sab(bytes: &[u8], category: &str, priority: i32) -> Command {
    Command::AppendSab {
        bytes: bytes.to_vec(),
        category: category.into(),
        paused: true,
        priority,
    }
}

async fn sab_rpc(engine: &UsenetEngine, scope: &UsenetCompatConfig, command: Command) -> Value {
    engine.queue_command(Sabnzbd, command, scope).await.unwrap()
}

#[tokio::test]
async fn consumer_replay_preserves_identity_and_rejects_conflicting_owners() {
    let fixture = Fixture::new();
    let scope = &fixture.scope;
    let engine = fixture.open();
    assert_eq!(rpc(&engine, scope, Command::Version).await, VERSION);
    let id = rpc(&engine, scope, append(NZB, TITLE, DRONE)).await;
    assert!(id.as_i64().unwrap() > 0);
    drop(engine);

    // Reopen SQLite and inspect before retrying. A replay cannot supply
    // missing caller metadata to a checkpoint that lost its original owner.
    let engine = fixture.open();
    let rows = rpc(&engine, scope, list()).await;
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["NZBID"], id);
    assert_eq!(rows[0]["NZBName"], TITLE);
    assert_eq!(
        rows[0]["Parameters"],
        json!([{"Name":"drone","Value":DRONE}])
    );
    assert!(rows[0].get("DestDir").is_none());
    assert!(!rows.to_string().contains("private-subject"));
    assert!(!rows
        .to_string()
        .contains(fixture.root.path().to_str().unwrap()));
    assert_eq!(rpc(&engine, scope, append(NZB, TITLE, DRONE)).await, id);

    // A second valid NZB with different bytes must not reuse the caller ID.
    let other = [NZB, b"\n"].concat();
    let legacy = |marker, verified_handoff| Command::Append {
        bytes: NZB.to_vec(),
        category: "tv".into(),
        paused: true,
        marker,
        verified_handoff,
        duplicate: None,
    };
    for conflict in [
        append(NZB, TITLE, &"b".repeat(32)),
        append(NZB, "Changed", DRONE),
        append(&other, TITLE, DRONE),
        legacy(None, false),
    ] {
        assert_eq!(rpc(&engine, scope, conflict).await, 0);
    }
    // A peer with a valid handoff grant and the exact visible marker
    // must not claim a consumer submission, even with identical bytes.
    let hash = monarr_core::usenet_job_id("usenet", NZB);
    let marker = engine.inner.jobs.read().await[&hash]
        .consumer
        .as_ref()
        .unwrap()
        .marker();
    let mut peer = scope.clone();
    peer.nzbget_export = None;
    peer.verified_handoff = true;
    fixture.web.write().await.usenet_compat = peer.clone();
    assert_eq!(rpc(&engine, &peer, list()).await, json!([]));
    assert_eq!(rpc(&engine, &peer, legacy(Some(marker), true)).await, 0);
    fixture.web.write().await.usenet_compat = scope.clone();

    let mut regular = AddTransferRequest::from_source(TransferSource::NzbBytes(NZB.to_vec()));
    regular.category = Some("tv".into());
    regular.paused = true;
    assert!(engine.add_transfer(regular).await.is_err());
    assert_eq!(rpc(&engine, scope, list()).await, rows);
}

#[tokio::test]
async fn consumer_priority_replay_preserves_a_local_reschedule() {
    let fixture = Fixture::new();
    let scope = &fixture.scope;
    let engine = fixture.open();
    let submit = |value| {
        let mut request = append(NZB, TITLE, DRONE);
        if let Command::AppendNzbget { priority, .. } = &mut request {
            *priority = value;
        }
        request
    };
    for bad in [-101, 101, 900] {
        assert_eq!(rpc(&engine, scope, submit(bad)).await, 0);
    }
    assert_eq!(rpc(&engine, scope, list()).await, json!([]));
    let id = rpc(&engine, scope, submit(50)).await;
    assert!(id.as_i64().unwrap() > 0);
    let hash = monarr_core::usenet_job_id("usenet", NZB);
    let schedule = engine.group_schedule(&hash).await.unwrap();
    assert_eq!(schedule.priority, 50);
    engine
        .set_group_schedule(&hash, schedule.added_at, -50, None)
        .await
        .unwrap();
    drop(engine);

    let engine = fixture.open();
    assert_eq!(rpc(&engine, scope, submit(50)).await, id);
    assert_eq!(rpc(&engine, scope, submit(-50)).await, 0);
    let rows = rpc(&engine, scope, list()).await;
    assert_eq!(rows[0]["Status"], "PAUSED");
    assert_eq!(rows[0]["MinPriority"], -50);
    assert_eq!(rows[0]["MaxPriority"], -50);
    let files = Command::Files {
        group: None,
        range: None,
    };
    let inputs = rpc(&engine, scope, files).await;
    assert_eq!(inputs[0]["Priority"], -50);
    assert_eq!(inputs[0]["Paused"], true);
}

#[tokio::test]
async fn consumer_file_commands_lose_access_after_local_binding() {
    use monarr_core::{UsenetFileMove, UsenetFileSelection};

    let fixture = Fixture::new();
    let scope = &fixture.scope;
    let engine = fixture.open();
    let nzb = br#"<nzb>
        <file subject="clip.mkv"><segments><segment bytes="10" number="1">clip@test.invalid</segment></segments></file>
        <file subject="clip.par2"><segments><segment bytes="5" number="1">par@test.invalid</segment></segments></file>
    </nzb>"#;
    let id = rpc(&engine, scope, append(nzb, TITLE, DRONE))
        .await
        .as_i64()
        .unwrap() as i32;
    let files = |group| Command::Files { group, range: None };
    let rows = rpc(&engine, scope, files(Some(id))).await;
    assert_eq!(rows.as_array().unwrap().len(), 2);
    let first = rows[0]["ID"].as_i64().unwrap() as i32;
    let toggle = |paused| Command::ToggleFiles {
        ids: [first].into(),
        paused,
    };
    assert_eq!(rpc(&engine, scope, toggle(true)).await, true);

    let hash = monarr_core::usenet_job_id("usenet", nzb);
    let db = engine.inner.db.read().await.clone().unwrap();
    // Resolve a request just before the local catalog claims the group.
    let grant = db
        .native_queue_identities(monarr_db::UsenetQueueLookup::Handoff(id))
        .await
        .unwrap()
        .pop()
        .unwrap();
    let before = db.usenet_checkpoints("usenet").await.unwrap();
    db.with_conn(move |conn| {
        conn.execute_batch(
            "INSERT INTO catalog_items(id,kind,title,root_path,created_at,updated_at)
             VALUES('series','series','Fixture','/tv','now','now');",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO transfer_bindings(id,info_hash,catalog_item_id,release_title,created_at,updated_at)
             VALUES('local',?1,'series','Fixture','now','now')",
            [hash],
        )
        .unwrap();
        Ok(())
    })
    .await
    .unwrap();
    for query in [list(), files(None), files(Some(id))] {
        assert_eq!(rpc(&engine, scope, query).await, json!([]));
    }
    // Switching protocol with the same consumer key must not broaden access.
    for cmd in [list(), Command::Toggle { id, paused: false }] {
        assert!(engine
            .queue_command(monarr_core::config::UsenetQueueDriver::Sabnzbd, cmd, scope)
            .await
            .is_err());
    }
    assert!(engine
        .control_native(
            &grant.info_hash,
            monarr_core::TransferAction::Resume,
            monarr_core::DeletePolicy::TorrentOnly,
            crate::ControlGuard::Queue(&grant, &scope.categories),
        )
        .await
        .is_err());
    assert!(db.save_usenet_file_order(&grant, &[1, 0]).await.is_err());
    for edit in [
        toggle(false),
        Command::PausePars {
            selection: UsenetFileSelection::Group(id),
            extra_only: false,
        },
        Command::MoveFiles {
            group: None,
            ids: vec![first],
            movement: UsenetFileMove::Bottom,
        },
    ] {
        assert_eq!(rpc(&engine, scope, edit).await, false);
    }
    let jobs = engine.inner.jobs.read().await;
    let rec = &jobs[&monarr_core::usenet_job_id("usenet", nzb)];
    assert_eq!(rec.info.state, monarr_core::TransferState::Paused);
    assert!(db
        .save_usenet_queue_control(&rec.info, &json!({}), &grant, Some(vec![]))
        .await
        .is_err());
    assert_eq!(db.usenet_checkpoints("usenet").await.unwrap(), before);
    assert!(rec.file_states[0].paused && !rec.file_states[1].paused);
    assert_eq!(rec.file_order, [0, 1]);
}

#[tokio::test]
async fn consumer_discovery_and_display_require_current_opt_in() {
    let fixture = Fixture::new();
    let engine = fixture.open();
    let scope = &fixture.scope;
    let mut disabled = scope.clone();
    disabled.nzbget_export = None;
    let mut invalid = scope.clone();
    invalid.nzbget_export.as_mut().unwrap().client_root = "/imports/../private".into();
    let mut mixed = scope.clone();
    mixed.verified_handoff = true;
    for grant in [&disabled, &invalid, &mixed] {
        fixture.web.write().await.usenet_compat = grant.clone();
        assert_eq!(rpc(&engine, grant, Command::Version).await, LEGACY);
        assert_eq!(rpc(&engine, grant, append(NZB, TITLE, DRONE)).await, 0);
    }

    fixture.web.write().await.usenet_compat = scope.clone();
    let mut outside = append(NZB, TITLE, DRONE);
    if let Command::AppendNzbget { category, .. } = &mut outside {
        *category = "movies".into();
    }
    assert_eq!(rpc(&engine, scope, outside).await, 0);
    assert_eq!(rpc(&engine, scope, list()).await, json!([]));
    let id = rpc(&engine, scope, append(NZB, TITLE, DRONE)).await;
    assert!(id.as_i64().unwrap() > 0);

    fixture.web.write().await.usenet_compat = disabled.clone();
    // A request authenticated before revocation must neither create a fresh
    // job nor disclose a previous submission's metadata.
    let stale = append(&[NZB, b"\n"].concat(), TITLE, &"a".repeat(32));
    assert_eq!(rpc(&engine, scope, stale).await, 0);
    if let Ok(stale) = engine.queue_command(Nzbget, list(), scope).await {
        assert!(!stale.to_string().contains(TITLE));
        assert!(!stale.to_string().contains(DRONE));
    }
    let rows = rpc(&engine, &disabled, list()).await;
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["NZBID"], id);
    assert!(rows[0]["NZBName"].as_str().unwrap().starts_with("monarr_"));
    assert_eq!(rows[0]["Parameters"], json!([]));
    assert!(!rows.to_string().contains(TITLE));
    assert!(!rows.to_string().contains(DRONE));
}

#[tokio::test]
async fn export_diagnostics_follow_live_grants_and_directory_permissions() {
    let fixture = Fixture::new();
    let engine = fixture.open();
    let status = || async { serde_json::to_value(engine.status().await).unwrap() };
    assert_eq!(status().await["nzbget_export"], "ready");

    let mut grant = fixture.scope.clone();
    grant.api_key = Some("${secret:queue.placeholder}".into());
    fixture.web.write().await.usenet_compat = grant;
    assert_eq!(status().await["nzbget_export"], "queue_key_required");
    let mut grant = fixture.scope.clone();
    grant.writable = false;
    fixture.web.write().await.usenet_compat = grant;
    assert_eq!(status().await["nzbget_export"], "write_required");
    let mut grant = fixture.scope.clone();
    grant.categories = vec!["".into(), "../private".into()];
    fixture.web.write().await.usenet_compat = grant;
    assert_eq!(status().await["nzbget_export"], "no_named_category");
    let mut grant = fixture.scope.clone();
    grant.nzbget_export.as_mut().unwrap().client_root = "/imports/../private".into();
    fixture.web.write().await.usenet_compat = grant;
    assert_eq!(status().await["nzbget_export"], "invalid_client_root");
    fixture.web.write().await.usenet_compat = fixture.scope.clone();
    let directory = &fixture.scope.nzbget_export.as_ref().unwrap().directory;
    std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o755)).unwrap();
    let report = status().await;
    assert_eq!(report["nzbget_export"], "directory_unavailable");
    for private in [directory.to_str().unwrap(), "/imports", "fixture"] {
        assert!(!report.to_string().contains(private));
    }
    assert_eq!(rpc(&engine, &fixture.scope, Command::Version).await, LEGACY);
    std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(status().await["nzbget_export"], "ready");
    fixture.web.write().await.usenet_compat.nzbget_export = None;
    assert!(status().await.get("nzbget_export").is_none());
}

#[tokio::test]
async fn consumer_history_rechecks_detached_output_after_restart() {
    use crate::tests::{make_yenc_part, spawn_mock_nntp_server, wait_for_state};
    use monarr_core::{config::NntpServerConfig, Module, TransferState};
    use std::sync::atomic::Ordering;
    use tokio_util::sync::CancellationToken;

    let fixture = Fixture::new();
    let scope = &fixture.scope;
    let payload = b"0123456789";
    let article = make_yenc_part("clip.mkv", payload.len(), 1, 1, 1, payload);
    let (port, calls, _, stop) =
        spawn_mock_nntp_server([("clip@test.invalid".into(), article)].into(), None).await;
    let engine = fixture.open_with_servers(vec![NntpServerConfig {
        name: "loopback".into(),
        host: "127.0.0.1".into(),
        port,
        use_tls: false,
        username: None,
        password: None,
        connections: 1,
        priority: 0,
    }]);
    let id = rpc(&engine, scope, append(NZB, TITLE, DRONE))
        .await
        .as_i64()
        .unwrap() as i32;
    assert!(id > 0);
    let hash = monarr_core::usenet_job_id("usenet", NZB);
    assert_eq!(
        rpc(&engine, scope, Command::Toggle { id, paused: false }).await,
        true
    );
    let worker = engine.clone();
    let cancel = CancellationToken::new();
    let run = cancel.clone();
    let task = tokio::spawn(async move { worker.run(run).await });
    let done = wait_for_state(&engine, &hash, TransferState::Completed).await;
    let history = || Command::List {
        history: true,
        start: 0,
        limit: 10,
        filters: Default::default(),
    };
    let result = rpc(&engine, scope, history()).await;
    assert_eq!(result[0]["NZBID"], id);
    assert_eq!(result[0]["Status"], "SUCCESS/ALL");
    assert_eq!(result[0]["MoveStatus"], "SUCCESS");
    assert_eq!(result[0]["UnpackStatus"], "NONE");
    let leaf = result[0]["DestDir"]
        .as_str()
        .unwrap()
        .strip_prefix("/imports/")
        .unwrap();
    assert!(leaf.starts_with("monarr-") && !leaf.contains('/'));
    let exported = scope
        .nzbget_export
        .as_ref()
        .unwrap()
        .directory
        .join(leaf)
        .join("clip.mkv");
    assert_eq!(std::fs::read(&exported).unwrap(), payload);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    cancel.cancel();
    task.await.unwrap().unwrap();
    stop.cancel();
    drop(engine);

    let engine = fixture.open();
    assert_eq!(rpc(&engine, scope, history()).await, result);
    // A key removal must cut off both new disclosures and in-flight polls.
    let proof = super::receipt(&engine.inner.jobs.read().await[&hash]).unwrap();
    let export = scope.nzbget_export.as_ref().unwrap().clone();
    fixture.web.write().await.usenet_compat.api_key = None;
    assert!(super::verify_history(
        &engine.inner,
        scope,
        export,
        [(id, proof)].into(),
        json!({"result":result})
    )
    .await
    .is_err());
    fixture.web.write().await.usenet_compat = scope.clone();
    std::fs::write(&exported, b"9876543210").unwrap();
    assert_eq!(rpc(&engine, scope, history()).await, json!([]));
    assert_eq!(std::fs::read(&done.files[0].path).unwrap(), payload);
}

#[tokio::test]
async fn sab_consumer_rejects_wrong_protocol_both_handoff_and_invalid_category() {
    assert!(UsenetCompatConfig::default().sabnzbd_export.is_none());
    let fixture = Fixture::new_sab();
    let scope = &fixture.scope;
    let engine = fixture.open();

    for cmd in [
        Command::Version,
        list(),
        append(NZB, TITLE, DRONE),
        Command::Toggle {
            id: 1,
            paused: false,
        },
    ] {
        assert!(engine.queue_command(Nzbget, cmd, scope).await.is_err());
    }
    for non_sab in [
        append(NZB, TITLE, DRONE),
        Command::Append {
            bytes: NZB.to_vec(),
            category: "tv".into(),
            paused: true,
            marker: None,
            verified_handoff: false,
            duplicate: None,
        },
    ] {
        assert_eq!(
            sab_rpc(&engine, scope, non_sab).await,
            json!({"status": false, "nzo_ids": []})
        );
    }

    let mut both = scope.clone();
    both.nzbget_export = scope.sabnzbd_export.clone();
    let mut handoff = scope.clone();
    handoff.verified_handoff = true;
    let mut disabled = scope.clone();
    disabled.sabnzbd_export = None;
    disabled.enabled = false;
    let mut read_only = scope.clone();
    read_only.writable = false;
    let mut missing_key = scope.clone();
    missing_key.api_key = Some("${secret:queue.placeholder}".into());
    let mut traversal_root = scope.clone();
    traversal_root.sabnzbd_export.as_mut().unwrap().client_root = "/imports/../private".into();
    let mut empty_root = scope.clone();
    empty_root.sabnzbd_export.as_mut().unwrap().client_root = String::new();
    let mut relative_root = scope.clone();
    relative_root.sabnzbd_export.as_mut().unwrap().client_root = "imports".into();

    for grant in [
        both,
        handoff,
        disabled,
        read_only,
        missing_key,
        traversal_root,
        empty_root,
        relative_root,
    ] {
        fixture.web.write().await.usenet_compat = grant.clone();
        let res = engine
            .queue_command(Sabnzbd, append_sab(NZB, "tv", 0), &grant)
            .await;
        assert!(res.map_or(true, |v| v == json!({"status": false, "nzo_ids": []})));
    }

    let mut wildcard = scope.clone();
    wildcard.categories = vec!["".into()];
    fixture.web.write().await.usenet_compat = wildcard.clone();
    assert_eq!(
        sab_rpc(&engine, &wildcard, append_sab(NZB, "", 0)).await,
        json!({"status": false, "nzo_ids": []})
    );

    fixture.web.write().await.usenet_compat = scope.clone();
    for bad in [
        append_sab(NZB, "movies", 0),
        append_sab(NZB, "", 0),
        append_sab(NZB, "*", 0),
        append_sab(NZB, "tv", -2),
        append_sab(NZB, "tv", 3),
    ] {
        assert_eq!(
            sab_rpc(&engine, scope, bad).await,
            json!({"status": false, "nzo_ids": []})
        );
    }
    assert_eq!(
        sab_rpc(&engine, scope, list()).await["queue"]["slots"],
        json!([])
    );
}

#[tokio::test]
async fn sab_consumer_replay_preserves_id_and_rejects_local_takeover() {
    let fixture = Fixture::new_sab();
    let scope = &fixture.scope;
    let engine = fixture.open();

    let added = sab_rpc(&engine, scope, append_sab(NZB, "tv", 0)).await;
    assert_eq!(added["status"], true);
    let nzo_id = added["nzo_ids"][0].as_str().unwrap().to_owned();
    let id: i32 = nzo_id
        .strip_prefix("SABnzbd_nzo_")
        .unwrap()
        .parse()
        .unwrap();
    assert!(id > 0);
    drop(engine);

    let engine = fixture.open();
    let q = sab_rpc(&engine, scope, list()).await;
    assert_eq!(q["queue"]["slots"].as_array().unwrap().len(), 1);
    assert_eq!(q["queue"]["slots"][0]["nzo_id"], nzo_id);
    assert!(!q.to_string().contains("private-subject"));
    assert!(!q
        .to_string()
        .contains(fixture.root.path().to_str().unwrap()));
    assert_eq!(
        sab_rpc(&engine, scope, append_sab(NZB, "tv", 0)).await,
        json!({"status": true, "nzo_ids": [nzo_id]})
    );
    assert_eq!(
        sab_rpc(&engine, scope, append_sab(NZB, "tv", 1)).await,
        json!({"status": false, "nzo_ids": []})
    );

    let hash = monarr_core::usenet_job_id("usenet", NZB);
    let marker = engine.inner.jobs.read().await[&hash]
        .consumer
        .as_ref()
        .unwrap()
        .marker();
    let mut peer = scope.clone();
    peer.sabnzbd_export = None;
    peer.verified_handoff = true;
    fixture.web.write().await.usenet_compat = peer.clone();
    assert_eq!(rpc(&engine, &peer, list()).await, json!([]));
    assert_eq!(
        rpc(
            &engine,
            &peer,
            Command::Append {
                bytes: NZB.to_vec(),
                category: "tv".into(),
                paused: true,
                marker: Some(marker),
                verified_handoff: true,
                duplicate: None,
            },
        )
        .await,
        0
    );
    fixture.web.write().await.usenet_compat = scope.clone();

    let mut regular = AddTransferRequest::from_source(TransferSource::NzbBytes(NZB.to_vec()));
    regular.category = Some("tv".into());
    regular.paused = true;
    assert!(engine.add_transfer(regular).await.is_err());

    let local_nzb = [NZB, b"\n"].concat();
    let mut local = AddTransferRequest::from_source(TransferSource::NzbBytes(local_nzb.clone()));
    local.category = Some("tv".into());
    local.paused = true;
    engine.add_transfer(local).await.unwrap();
    assert_eq!(
        sab_rpc(&engine, scope, append_sab(&local_nzb, "tv", 0)).await,
        json!({"status": false, "nzo_ids": []})
    );
    assert_eq!(sab_rpc(&engine, scope, list()).await, q);
}

#[tokio::test]
async fn sab_consumer_switch_or_revoke_rejects_stage_read_and_control() {
    use monarr_core::{TransferState, UsenetFileMove};
    use tokio_util::sync::CancellationToken;

    let fixture = Fixture::new_sab();
    let scope = &fixture.scope;
    let engine = fixture.open();

    let added = sab_rpc(&engine, scope, append_sab(NZB, "tv", 0)).await;
    let nzo_id = added["nzo_ids"][0].as_str().unwrap();
    let id: i32 = nzo_id
        .strip_prefix("SABnzbd_nzo_")
        .unwrap()
        .parse()
        .unwrap();
    assert!(engine
        .queue_command(
            Sabnzbd,
            Command::Files {
                group: Some(id),
                range: None,
            },
            scope,
        )
        .await
        .is_err());
    let first = {
        let db = engine.inner.db.read().await.clone().unwrap();
        let identity = db
            .native_queue_identities(monarr_db::UsenetQueueLookup::Id(id))
            .await
            .unwrap()
            .pop()
            .unwrap();
        i32::try_from(identity.first_file_id).unwrap()
    };
    let hash = monarr_core::usenet_job_id("usenet", NZB);

    let mut nzbget_grant = scope.clone();
    nzbget_grant.nzbget_export = nzbget_grant.sabnzbd_export.take();
    fixture.web.write().await.usenet_compat = nzbget_grant.clone();
    assert!(engine.queue_command(Sabnzbd, list(), scope).await.is_err());
    assert!(engine
        .queue_command(Sabnzbd, Command::Toggle { id, paused: false }, scope,)
        .await
        .is_err());
    assert_eq!(rpc(&engine, &nzbget_grant, list()).await, json!([]));
    assert_eq!(
        rpc(
            &engine,
            &nzbget_grant,
            Command::Files {
                group: Some(id),
                range: None,
            },
        )
        .await,
        json!([])
    );
    assert!(engine
        .queue_command(Nzbget, Command::Toggle { id, paused: false }, &nzbget_grant,)
        .await
        .is_err());
    {
        let mut jobs = engine.inner.jobs.write().await;
        jobs.get_mut(&hash).unwrap().info.state = TransferState::Checking;
    }
    assert!(
        super::stage(&engine.inner, &hash, &[], &CancellationToken::new())
            .await
            .is_err()
    );
    {
        let mut jobs = engine.inner.jobs.write().await;
        jobs.get_mut(&hash).unwrap().info.state = TransferState::Paused;
    }

    let mut revoked = scope.clone();
    revoked.sabnzbd_export = None;
    fixture.web.write().await.usenet_compat = revoked.clone();
    assert_eq!(
        sab_rpc(&engine, &revoked, list()).await["queue"]["slots"],
        json!([])
    );
    assert_eq!(
        sab_rpc(
            &engine,
            &revoked,
            Command::Files {
                group: Some(id),
                range: None,
            },
        )
        .await["files"],
        json!([])
    );
    assert!(engine
        .queue_command(Sabnzbd, Command::Toggle { id, paused: false }, &revoked,)
        .await
        .is_err());
    assert_eq!(
        sab_rpc(
            &engine,
            &revoked,
            Command::MoveFiles {
                group: Some(id),
                ids: vec![first],
                movement: UsenetFileMove::Bottom,
            },
        )
        .await["status"],
        false
    );
    assert_eq!(
        sab_rpc(&engine, &revoked, Command::SabPriority { id, priority: 1 },).await["position"],
        -1
    );
    {
        let mut jobs = engine.inner.jobs.write().await;
        jobs.get_mut(&hash).unwrap().info.state = TransferState::Checking;
    }
    assert!(
        super::stage(&engine.inner, &hash, &[], &CancellationToken::new())
            .await
            .is_err()
    );
    {
        let mut jobs = engine.inner.jobs.write().await;
        jobs.get_mut(&hash).unwrap().info.state = TransferState::Paused;
    }
    assert_eq!(
        engine.inner.jobs.read().await[&hash].info.state,
        TransferState::Paused
    );
}

#[tokio::test]
async fn sab_consumer_history_rechecks_tampered_export_after_restart() {
    use crate::tests::{make_yenc_part, spawn_mock_nntp_server, wait_for_state};
    use monarr_core::{config::NntpServerConfig, Module, TransferState};
    use std::sync::atomic::Ordering;
    use tokio_util::sync::CancellationToken;

    let fixture = Fixture::new_sab();
    let scope = &fixture.scope;
    let payload = b"0123456789";
    let article = make_yenc_part("clip.mkv", payload.len(), 1, 1, 1, payload);
    let (port, calls, _, stop) =
        spawn_mock_nntp_server([("clip@test.invalid".into(), article)].into(), None).await;
    let engine = fixture.open_with_servers(vec![NntpServerConfig {
        name: "loopback".into(),
        host: "127.0.0.1".into(),
        port,
        use_tls: false,
        username: None,
        password: None,
        connections: 1,
        priority: 0,
    }]);
    let added = sab_rpc(&engine, scope, append_sab(NZB, "tv", 0)).await;
    let nzo_id = added["nzo_ids"][0].as_str().unwrap().to_owned();
    let id: i32 = nzo_id
        .strip_prefix("SABnzbd_nzo_")
        .unwrap()
        .parse()
        .unwrap();
    assert!(id > 0);
    let hash = monarr_core::usenet_job_id("usenet", NZB);
    assert_eq!(
        sab_rpc(&engine, scope, Command::Toggle { id, paused: false }).await,
        json!({"status": true, "nzo_ids": [nzo_id]})
    );
    let worker = engine.clone();
    let cancel = CancellationToken::new();
    let run = cancel.clone();
    let task = tokio::spawn(async move { worker.run(run).await });
    let done = wait_for_state(&engine, &hash, TransferState::Completed).await;
    let history = || Command::List {
        history: true,
        start: 0,
        limit: 10,
        filters: Default::default(),
    };
    let result = sab_rpc(&engine, scope, history()).await;
    assert_eq!(result["history"]["slots"].as_array().unwrap().len(), 1);
    assert_eq!(result["history"]["slots"][0]["nzo_id"], nzo_id);
    assert_eq!(result["history"]["slots"][0]["status"], "Completed");
    let leaf = result["history"]["slots"][0]["storage"]
        .as_str()
        .unwrap()
        .strip_prefix("/imports/")
        .unwrap();
    assert!(leaf.starts_with("monarr-") && !leaf.contains('/'));
    assert!(!result.to_string().contains("private-subject"));
    assert!(!result
        .to_string()
        .contains(fixture.root.path().to_str().unwrap()));
    let exported = scope
        .sabnzbd_export
        .as_ref()
        .unwrap()
        .directory
        .join(leaf)
        .join("clip.mkv");
    assert_eq!(std::fs::read(&exported).unwrap(), payload);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    cancel.cancel();
    task.await.unwrap().unwrap();
    stop.cancel();
    drop(engine);

    let engine = fixture.open();
    assert_eq!(sab_rpc(&engine, scope, history()).await, result);
    let proof = super::receipt(&engine.inner.jobs.read().await[&hash]).unwrap();
    let export = scope.sabnzbd_export.as_ref().unwrap().clone();
    fixture.web.write().await.usenet_compat.api_key = None;
    assert!(super::verify_history(
        &engine.inner,
        scope,
        export,
        [(id, proof)].into(),
        result.clone(),
    )
    .await
    .is_err());
    fixture.web.write().await.usenet_compat = scope.clone();
    std::fs::write(&exported, b"9876543210").unwrap();
    let tampered = sab_rpc(&engine, scope, history()).await;
    assert_eq!(tampered["history"]["slots"], json!([]));
    assert_eq!(std::fs::read(&done.files[0].path).unwrap(), payload);
}

#[tokio::test]
async fn ordinary_nzbget_export_append_replay_shape_and_conflicts() {
    use monarr_core::{UsenetDuplicateMode, UsenetDuplicatePolicy};

    let fixture = Fixture::new();
    let scope = &fixture.scope;
    let engine = fixture.open();

    let policy = UsenetDuplicatePolicy {
        name: TITLE.into(),
        key: "series=1-S01E01".into(),
        score: 10,
        mode: UsenetDuplicateMode::Score,
        initial_priority: None,
        initial_top: false,
    };
    let ordinary =
        |bytes: &[u8], category: &str, duplicate: Option<UsenetDuplicatePolicy>| Command::Append {
            bytes: bytes.to_vec(),
            category: category.into(),
            paused: true,
            marker: None,
            verified_handoff: false,
            duplicate,
        };

    let id = rpc(&engine, scope, ordinary(NZB, "tv", Some(policy.clone()))).await;
    assert!(id.as_i64().unwrap() > 0);
    drop(engine);

    let engine = fixture.open();
    let rows = rpc(&engine, scope, list()).await;
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["NZBID"], id);
    assert_eq!(rows[0]["NZBName"], TITLE);
    assert_eq!(rows[0]["Parameters"], json!([]));
    assert!(rows[0].get("DestDir").is_none());
    assert!(!rows.to_string().contains("private-subject"));
    assert!(!rows
        .to_string()
        .contains(fixture.root.path().to_str().unwrap()));

    let hash = monarr_core::usenet_job_id("usenet", NZB);
    let (marker, drone) = {
        let jobs = engine.inner.jobs.read().await;
        let ticket = jobs[&hash].consumer.as_ref().unwrap();
        (ticket.marker(), ticket.drone.clone())
    };
    assert!(!rows.to_string().contains(&marker));
    assert!(!rows.to_string().contains(&drone));

    // Lost-reply replay after restart returns the exact NZBID.
    assert_eq!(
        rpc(&engine, scope, ordinary(NZB, "tv", Some(policy.clone()))).await,
        id
    );

    let mut changed_title = policy.clone();
    changed_title.name = "Changed.S01E01".into();
    let mut changed_score = policy.clone();
    changed_score.score = 20;
    let mut invalid_title = policy.clone();
    invalid_title.name = "monarr_reserved".into();
    let other_bytes = [NZB, b"\n"].concat();

    for conflict in [
        ordinary(NZB, "tv", None),
        ordinary(NZB, "tv", Some(changed_title)),
        ordinary(NZB, "tv", Some(changed_score)),
        ordinary(NZB, "tv", Some(invalid_title)),
        ordinary(NZB, "movies", Some(policy.clone())),
        ordinary(NZB, "", Some(policy.clone())),
        ordinary(&other_bytes, "tv", None),
        append(NZB, TITLE, DRONE),
    ] {
        assert_eq!(rpc(&engine, scope, conflict).await, 0);
    }

    // Peer handoff conflict (even with exact internal marker).
    let mut peer = scope.clone();
    peer.nzbget_export = None;
    peer.verified_handoff = true;
    fixture.web.write().await.usenet_compat = peer.clone();
    assert_eq!(rpc(&engine, &peer, list()).await, json!([]));
    assert_eq!(
        rpc(
            &engine,
            &peer,
            Command::Append {
                bytes: NZB.to_vec(),
                category: "tv".into(),
                paused: true,
                marker: Some(marker),
                verified_handoff: true,
                duplicate: None,
            },
        )
        .await,
        0
    );
    assert_eq!(
        rpc(&engine, &peer, ordinary(NZB, "tv", Some(policy.clone()))).await,
        0
    );

    // SABnzbd conflict.
    let mut sab_scope = scope.clone();
    sab_scope.sabnzbd_export = sab_scope.nzbget_export.take();
    fixture.web.write().await.usenet_compat = sab_scope.clone();
    assert_eq!(
        sab_rpc(&engine, &sab_scope, list()).await["queue"]["slots"],
        json!([])
    );
    assert_eq!(
        sab_rpc(&engine, &sab_scope, append_sab(NZB, "tv", 0)).await,
        json!({"status": false, "nzo_ids": []})
    );

    // Foreign export route conflict.
    let mut foreign_route = scope.clone();
    foreign_route.nzbget_export.as_mut().unwrap().client_root = "/other-imports".into();
    fixture.web.write().await.usenet_compat = foreign_route.clone();
    assert_eq!(rpc(&engine, &foreign_route, list()).await, json!([]));
    assert_eq!(
        rpc(
            &engine,
            &foreign_route,
            ordinary(NZB, "tv", Some(policy.clone()))
        )
        .await,
        0
    );

    // Key revocation blocks new ordinary appends.
    let mut no_key = scope.clone();
    no_key.api_key = None;
    fixture.web.write().await.usenet_compat = no_key.clone();
    assert_eq!(
        rpc(
            &engine,
            &no_key,
            ordinary(&other_bytes, "tv", Some(policy.clone()))
        )
        .await,
        0
    );

    // Disabling nzbget_export redacts display metadata and blocks stale export appends.
    let mut disabled = scope.clone();
    disabled.nzbget_export = None;
    fixture.web.write().await.usenet_compat = disabled.clone();
    assert_eq!(
        rpc(&engine, scope, ordinary(&other_bytes, "tv", Some(policy))).await,
        0
    );
    let redacted = rpc(&engine, &disabled, list()).await;
    assert_eq!(redacted.as_array().unwrap().len(), 1);
    assert_eq!(redacted[0]["NZBID"], id);
    assert!(redacted[0]["NZBName"]
        .as_str()
        .unwrap()
        .starts_with("monarr_"));
    assert_eq!(redacted[0]["Parameters"], json!([]));
    assert!(!redacted.to_string().contains(TITLE));

    fixture.web.write().await.usenet_compat = scope.clone();
    let mut regular = AddTransferRequest::from_source(TransferSource::NzbBytes(NZB.to_vec()));
    regular.category = Some("tv".into());
    regular.paused = true;
    assert!(engine.add_transfer(regular).await.is_err());
}

#[tokio::test]
async fn ordinary_nzbget_export_score_preemption_and_route_scoped_demotion() {
    use monarr_core::{TransferState, UsenetDuplicateMode, UsenetDuplicatePolicy};

    let fixture = Fixture::new();
    let scope_a = &fixture.scope;
    let foreign_dir = fixture.root.path().canonicalize().unwrap().join("export-b");
    std::fs::create_dir(&foreign_dir).unwrap();
    std::fs::set_permissions(&foreign_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut scope_b = scope_a.clone();
    scope_b.nzbget_export = Some(NzbgetExportConfig {
        directory: foreign_dir,
        client_root: "/imports-b".into(),
    });

    let nzb_low = NZB.to_vec();
    let nzb_foreign = [NZB, b"\n<!--foreign-->"].concat();
    let nzb_high = [NZB, b"\n<!--high-->"].concat();
    let hash_low = monarr_core::usenet_job_id("usenet", &nzb_low);

    let ordinary = |bytes: Vec<u8>, name: &str, score: i32| Command::Append {
        bytes,
        category: "tv".into(),
        paused: true,
        marker: None,
        verified_handoff: false,
        duplicate: Some(UsenetDuplicatePolicy {
            name: name.into(),
            key: "series=42-S01E01".into(),
            score,
            mode: UsenetDuplicateMode::Score,
            initial_priority: None,
            initial_top: false,
        }),
    };

    let engine = fixture.open();
    let id_low = rpc(
        &engine,
        scope_a,
        ordinary(nzb_low.clone(), "Show.S01E01.720p", 10),
    )
    .await;
    assert!(id_low.as_i64().unwrap() > 0);

    // Same duplicate key on a foreign export route must leave route A's owner untouched.
    fixture.web.write().await.usenet_compat = scope_b.clone();
    let id_foreign = rpc(
        &engine,
        &scope_b,
        ordinary(nzb_foreign.clone(), "Show.S01E01.Foreign", 50),
    )
    .await;
    assert!(id_foreign.as_i64().unwrap() > 0);
    let rows_b = rpc(&engine, &scope_b, list()).await;
    assert_eq!(rows_b.as_array().unwrap().len(), 1);
    assert_eq!(rows_b[0]["NZBID"], id_foreign);
    assert_eq!(rows_b[0]["NZBName"], "Show.S01E01.Foreign");
    assert_eq!(rows_b[0]["Parameters"], json!([]));

    fixture.web.write().await.usenet_compat = scope_a.clone();
    let rows_a_before = rpc(&engine, scope_a, list()).await;
    assert_eq!(rows_a_before.as_array().unwrap().len(), 1);
    assert_eq!(rows_a_before[0]["NZBID"], id_low);
    assert_eq!(rows_a_before[0]["NZBName"], "Show.S01E01.720p");
    assert_eq!(
        engine.inner.jobs.read().await[&hash_low].info.client_state,
        None
    );

    // Higher-score upload on route A preempts and demotes route A's earlier owner.
    let id_high = rpc(
        &engine,
        scope_a,
        ordinary(nzb_high.clone(), "Show.S01E01.1080p", 100),
    )
    .await;
    assert!(id_high.as_i64().unwrap() > 0);
    assert_ne!(id_high, id_low);
    let rows_a_after = rpc(&engine, scope_a, list()).await;
    assert_eq!(rows_a_after.as_array().unwrap().len(), 1);
    assert_eq!(rows_a_after[0]["NZBID"], id_high);
    assert_eq!(rows_a_after[0]["NZBName"], "Show.S01E01.1080p");
    assert_eq!(rows_a_after[0]["Parameters"], json!([]));
    drop(engine);

    // Restart must preserve both the winner and the DB-persisted demotion within route A.
    let engine = fixture.open();
    let rows_reopened = rpc(&engine, scope_a, list()).await;
    assert_eq!(rows_reopened.as_array().unwrap().len(), 1);
    assert_eq!(rows_reopened[0]["NZBID"], id_high);
    assert_eq!(rows_reopened[0]["NZBName"], "Show.S01E01.1080p");
    assert_eq!(rows_reopened[0]["Parameters"], json!([]));
    assert_eq!(
        rpc(
            &engine,
            scope_a,
            ordinary(nzb_high, "Show.S01E01.1080p", 100),
        )
        .await,
        id_high
    );
    assert_eq!(
        rpc(&engine, scope_a, ordinary(nzb_low, "Show.S01E01.720p", 10)).await,
        id_low
    );
    {
        let jobs = engine.inner.jobs.read().await;
        assert_eq!(jobs.len(), 3);
        let demoted = &jobs[&hash_low];
        assert_eq!(demoted.info.state, TransferState::Paused);
        assert_eq!(demoted.info.client_state.as_deref(), Some("dupe_backup"));
    }
    let rows_after_retry = rpc(&engine, scope_a, list()).await;
    assert_eq!(rows_after_retry.as_array().unwrap().len(), 1);
    assert_eq!(rows_after_retry[0]["NZBID"], id_high);
    assert_eq!(rows_after_retry[0]["NZBName"], "Show.S01E01.1080p");
    assert_eq!(rows_after_retry[0]["Parameters"], json!([]));

    // Foreign route B's job remains untouched after route A's preemption and restart.
    fixture.web.write().await.usenet_compat = scope_b.clone();
    let rows_b_after = rpc(&engine, &scope_b, list()).await;
    assert_eq!(rows_b_after.as_array().unwrap().len(), 1);
    assert_eq!(rows_b_after[0]["NZBID"], id_foreign);
    assert_eq!(rows_b_after[0]["NZBName"], "Show.S01E01.Foreign");
    assert_eq!(rows_b_after[0]["Parameters"], json!([]));
}

#[cfg(unix)]
#[tokio::test]
async fn compat_and_offline_exports_stay_isolated_from_quarantined_predecessor_jobs() {
    use monarr_db::rusqlite::params;

    let fixture = Fixture::new();
    let root = fixture.root.path().canonicalize().unwrap();
    let offline_dir = root.join("offline_export");
    std::fs::create_dir_all(&offline_dir).unwrap();
    std::fs::set_permissions(&offline_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let offline_receipt = offline_dir.join("transition-export.json");
    let offline_payload = b"{\"format\":\"monarr.offline_export.v1\",\"kept\":true}\n";
    std::fs::write(&offline_receipt, offline_payload).unwrap();

    // Seed retired predecessor SABnzbd and NZBGet jobs in SQLite before opening the engine
    // (monarr.db enforces locking_mode=EXCLUSIVE).
    let sab_old_hash = "c".repeat(40);
    let nzb_old_hash = "d".repeat(40);
    {
        let db = Database::open(&root.join("test.sqlite")).unwrap();
        db.with_conn({
            let sab_h = sab_old_hash.clone();
            let nzb_h = nzb_old_hash.clone();
            move |conn| {
                for (hash, inst, driver, marker) in [
                    (&sab_h, "sab-old", "sabnzbd", "old-sab-marker"),
                    (&nzb_h, "nzbget-old", "nzbget", "old-nzb-marker"),
                ] {
                    let cp = json!({
                        "driver": driver,
                        "marker": marker,
                        "remote_id": format!("remote-{inst}"),
                        "info": {
                            "id": hash,
                            "info_hash": hash,
                            "name": format!("Retired.{inst}.Release"),
                            "save_path": "/downloads/legacy-secret",
                            "backend": "usenet",
                            "instance_id": inst,
                            "state": "downloading",
                            "progress": 0.4,
                            "total_bytes": 4096,
                            "downloaded_bytes": 1024
                        }
                    })
                    .to_string();
                    conn.execute(
                        "INSERT INTO usenet_jobs(info_hash,instance_id,checkpoint,generation,manifest,removed,updated_at)
                         VALUES(?1,?2,?3,'gen-legacy',NULL,0,'2026-12-01T00:00:00Z')",
                        params![hash, inst, cp],
                    )
                    .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))?;
                    conn.execute(
                        "INSERT INTO external_usenet_submissions(instance_id,info_hash,generation,driver,marker,category,state,updated_at)
                         VALUES(?1,?2,'gen-legacy',?3,?4,'tv','accepted','2026-12-01T00:00:00Z')",
                        params![inst, hash, driver, marker],
                    )
                    .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))?;
                }
                Ok(())
            }
        })
        .await
        .unwrap();
    }

    let engine = fixture.open();
    let nzb_compat = br#"<nzb><file subject="compat-keep"><segments><segment bytes="42" number="1">compat1@example.invalid</segment></segments></file></nzb>"#;
    let id = rpc(
        &engine,
        &fixture.scope,
        append(
            nzb_compat,
            "Compat.Show",
            "11112222333344445555666677778888",
        ),
    )
    .await
    .as_i64()
    .unwrap() as i32;
    assert!(id > 0);
    drop(engine);

    // Reopen engine: W13 inbound compat sees ONLY its compat job, never quarantined predecessor rows,
    // and offline exports + quarantined predecessor rows stay completely untouched.
    let reopened = fixture.open();
    let rows = rpc(&reopened, &fixture.scope, list()).await;
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["NZBID"], id);
    let dumped = rows.to_string();
    assert!(!dumped.contains("sab-old"));
    assert!(!dumped.contains("nzbget-old"));
    assert!(!dumped.contains("legacy-secret"));

    let history = rpc(
        &reopened,
        &fixture.scope,
        Command::List {
            history: true,
            start: 0,
            limit: 20,
            filters: Default::default(),
        },
    )
    .await;
    assert!(history.as_array().unwrap().is_empty());
    drop(reopened);

    let db = Database::open(&root.join("test.sqlite")).unwrap();
    let persisted: Vec<(String, String, Option<String>, i64)> = db
        .with_conn({
            let sab_h = sab_old_hash.clone();
            let nzb_h = nzb_old_hash.clone();
            move |conn| {
                let mut stmt = conn
                    .prepare("SELECT info_hash, instance_id, manifest, removed FROM usenet_jobs WHERE info_hash IN (?1, ?2) ORDER BY info_hash")
                    .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))?;
                let out = stmt
                    .query_map(params![sab_h, nzb_h], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                    })
                    .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))?
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(|e| monarr_core::MonarrError::Database(e.to_string()))?;
                Ok(out)
            }
        })
        .await
        .unwrap();
    assert_eq!(
        persisted,
        vec![
            (sab_old_hash, "sab-old".to_string(), None, 0),
            (nzb_old_hash, "nzbget-old".to_string(), None, 0),
        ]
    );
    assert_eq!(std::fs::read(&offline_receipt).unwrap(), offline_payload);
}
