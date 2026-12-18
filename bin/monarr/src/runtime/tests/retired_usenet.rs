use super::{test_monarr_config, TempDirGuard};
use crate::runtime::*;
use chrono::Utc;
use monarr_core::config::{UsenetQueueConfig, UsenetQueueDriver};
use monarr_core::{
    AddTransferRequest, DeletePolicy, MonarrConfig, MonarrError, MonarrEvent, SecretString,
    TransferAction, TransferBackendKind, TransferBinding, TransferBindingState, TransferSource,
    UsenetJobEdit, UsenetJobOperation, UsenetQueueCommand,
};
use monarr_db::rusqlite::params;
use monarr_db::{Database, UsenetImport};
use monarr_kernel::ControlPlane;
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

fn make_nzb(subject: &str, msg_id: &str) -> Vec<u8> {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?><nzb><file poster="test@monarr.local" subject="{subject}"><groups><group>alt.binaries.test</group></groups><segments><segment bytes="1024" number="1">{msg_id}</segment></segments></file></nzb>"#
    )
    .into_bytes()
}

#[derive(Debug, PartialEq, Eq)]
struct FileSurvivalSnapshot {
    bytes: Vec<u8>,
    len: u64,
    #[cfg(unix)]
    dev_ino: (u64, u64),
}

fn capture_file_survival(path: &std::path::Path) -> FileSurvivalSnapshot {
    let bytes = std::fs::read(path).expect("read legacy file payload");
    let meta = std::fs::metadata(path).expect("stat legacy file");
    #[cfg(unix)]
    let dev_ino = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    };
    FileSurvivalSnapshot {
        bytes,
        len: meta.len(),
        #[cfg(unix)]
        dev_ino,
    }
}

type RetiredUsenetJobRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    i64,
    String,
);

type RetiredExternalSubmissionRow = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    Option<String>,
    String,
);

#[derive(Debug, PartialEq, Eq)]
struct DbSnapshot {
    usenet_jobs: Vec<RetiredUsenetJobRow>,
    external_submissions: Vec<RetiredExternalSubmissionRow>,
    transfer_bindings: Vec<(String, String, String, String, String, i64, String)>,
    grab_history: Vec<(String, Option<String>, String)>,
    media_files: Vec<(String, String, String)>,
}

async fn capture_db_snapshot(db: &Database) -> DbSnapshot {
    db.with_conn(|conn| {
        let map_err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());

        let mut stmt = conn
            .prepare(
                "SELECT info_hash, instance_id, checkpoint, generation, manifest, removed, updated_at
                 FROM usenet_jobs ORDER BY info_hash",
            )
            .map_err(map_err)?;
        let usenet_jobs = stmt
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            })
            .map_err(map_err)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(map_err)?;

        let mut stmt = conn
            .prepare(
                "SELECT instance_id, info_hash, generation, binding_id, driver, marker, category,
                        nzb_sha256, remote_id, state, reason, updated_at
                 FROM external_usenet_submissions
                 ORDER BY instance_id, info_hash, generation",
            )
            .map_err(map_err)?;
        let external_submissions = stmt
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                    r.get(9)?,
                    r.get(10)?,
                    r.get(11)?,
                ))
            })
            .map_err(map_err)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(map_err)?;

        let mut stmt = conn
            .prepare(
                "SELECT id, info_hash, catalog_item_id, release_title, state, blocklisted, updated_at
                 FROM transfer_bindings ORDER BY id",
            )
            .map_err(map_err)?;
        let transfer_bindings = stmt
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            })
            .map_err(map_err)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(map_err)?;

        let mut stmt = conn
            .prepare("SELECT id, info_hash, outcome FROM grab_history ORDER BY id")
            .map_err(map_err)?;
        let grab_history = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(map_err)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(map_err)?;

        let mut stmt = conn
            .prepare("SELECT id, catalog_item_id, path FROM media_files ORDER BY id")
            .map_err(map_err)?;
        let media_files = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(map_err)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(map_err)?;

        Ok(DbSnapshot {
            usenet_jobs,
            external_submissions,
            transfer_bindings,
            grab_history,
            media_files,
        })
    })
    .await
    .expect("capture db snapshot")
}

async fn spawn_fake_provider() -> (String, Arc<AtomicUsize>, CancellationToken) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake legacy provider");
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let stop = CancellationToken::new();

    let hits_srv = Arc::clone(&hits);
    let stop_srv = stop.clone();
    tokio::spawn(async move {
        loop {
            let accepted = tokio::select! {
                _ = stop_srv.cancelled() => break,
                res = listener.accept() => res,
            };
            let Ok((mut socket, _)) = accepted else {
                break;
            };
            hits_srv.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 256];
            let _ = socket.read(&mut buf).await;
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await;
        }
    });

    (format!("http://{addr}/api"), hits, stop)
}

#[tokio::test]
async fn retired_usenet_config_refuses_enabled_legacy_queues_and_non_native_default_with_redacted_errors(
) {
    let tmp = TempDirGuard::new("monarr-retired-usenet-cfg");

    // 1. Enabled legacy [[usenet.queues]] must be refused at runtime boot with
    //    an actionable, redacted error.
    let mut cfg_enabled_queue = test_monarr_config(&tmp.0);
    cfg_enabled_queue.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg_enabled_queue.modules.usenet = true;
    cfg_enabled_queue.usenet.queues.push(UsenetQueueConfig {
        id: "sab-main".into(),
        enabled: true,
        driver: UsenetQueueDriver::Sabnzbd,
        url: "http://sabuser:sabpass@127.0.0.1:8080".into(),
        username: Some("sabuser".into()),
        api_key: Some(SecretString::new("sab-secret-api-key-9999")),
        password: Some(SecretString::new("sab-secret-password-8888")),
        ..Default::default()
    });
    let err = match MonarrRuntime::build(cfg_enabled_queue).await {
        Ok(_) => panic!("enabled legacy [[usenet.queues]] must be refused"),
        Err(e) => e,
    };
    assert!(matches!(err, MonarrError::Config(_)), "{err:?}");
    let msg = err.to_string();
    assert!(msg.contains("[[usenet.queues]]"), "{msg}");
    assert!(
        msg.contains("[usenet]") && msg.contains("[[usenet.servers]]"),
        "{msg}"
    );
    assert!(!msg.contains("sab-secret-api-key-9999"), "{msg}");
    assert!(!msg.contains("sab-secret-password-8888"), "{msg}");
    assert!(!msg.contains("sabpass"), "{msg}");

    // 2. Non-native default_instance must be refused at runtime boot and TOML parse.
    let mut cfg_bad_default = test_monarr_config(&tmp.0);
    cfg_bad_default.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg_bad_default.modules.usenet = true;
    cfg_bad_default.usenet.default_instance = Some("sab-main".into());
    let err = match MonarrRuntime::build(cfg_bad_default).await {
        Ok(_) => panic!("non-native default_instance must be refused"),
        Err(e) => e,
    };
    assert!(matches!(err, MonarrError::Config(_)), "{err:?}");
    assert!(err.to_string().contains("usenet.default_instance"), "{err}");

    let toml_err = MonarrConfig::from_toml_str(
        r#"
        [modules]
        usenet = true

        [usenet]
        default_instance = "nzbget-legacy"
        "#,
    )
    .expect_err("TOML with non-native default_instance must be refused");
    assert!(matches!(toml_err, MonarrError::Config(_)), "{toml_err:?}");

    // 3. Disabled legacy [[usenet.queues]] + native default_instance ("usenet")
    //    boots cleanly without registering any external Usenet instance.
    let mut cfg_disabled_queue = test_monarr_config(&tmp.0);
    cfg_disabled_queue.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg_disabled_queue.modules.usenet = true;
    cfg_disabled_queue.usenet.default_instance = Some("usenet".into());
    cfg_disabled_queue.usenet.queues.push(UsenetQueueConfig {
        id: "sab-disabled".into(),
        enabled: false,
        driver: UsenetQueueDriver::Sabnzbd,
        url: "http://127.0.0.1:9/sab".into(),
        api_key: Some(SecretString::new("disabled-key")),
        ..Default::default()
    });
    let rt = MonarrRuntime::build(cfg_disabled_queue)
        .await
        .expect("disabled legacy queue should allow native-only boot");
    let status = rt.status_json().await.expect("status_json");
    assert_eq!(status["usenet"]["external_instances"], json!([]));
    assert!(rt
        .list_transfers()
        .await
        .expect("list_transfers")
        .is_empty());
    rt.shutdown(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn retired_usenet_legacy_jobs_and_external_submissions_stay_inert_across_reopens_and_controls(
) {
    let tmp = TempDirGuard::new("monarr-retired-usenet-db");
    let db_path = tmp.0.join("monarr.db");
    let (fake_provider_url, provider_hits, provider_stop) = spawn_fake_provider().await;

    let nzb_unsent = make_nzb("Legacy.Unsent.Show.S01E01", "unsent-1@test");
    let nzb_unknown = make_nzb("Legacy.Unknown.Show.S01E02", "unknown-2@test");
    let nzb_accepted = make_nzb("Legacy.Accepted.Show.S01E03", "accepted-3@test");
    let nzb_completed = make_nzb("Legacy.Completed.Movie.2025", "completed-4@test");
    let nzb_paused = make_nzb("Legacy.Paused.Show.S01E05", "paused-5@test");
    let nzb_legacy_derived = make_nzb("Legacy.Derived.Show.S01E06", "derived-6@test");

    // Forced-collision hashes (computed with native "usenet" instance) alongside a hash
    // actually derived from a retired legacy instance ("sab-legacy").
    let hash_unsent = monarr_core::usenet_job_id("usenet", &nzb_unsent);
    let hash_unknown = monarr_core::usenet_job_id("usenet", &nzb_unknown);
    let hash_accepted = monarr_core::usenet_job_id("usenet", &nzb_accepted);
    let hash_completed = monarr_core::usenet_job_id("usenet", &nzb_completed);
    let hash_paused = monarr_core::usenet_job_id("usenet", &nzb_paused);
    let hash_legacy_derived = monarr_core::usenet_job_id("sab-legacy", &nzb_legacy_derived);
    assert_ne!(
        hash_legacy_derived,
        monarr_core::usenet_job_id("usenet", &nzb_legacy_derived)
    );

    let completed_save_path = tmp.0.join("downloads/usenet/Legacy.Completed.Movie.2025");
    let completed_file_path = completed_save_path.join("Legacy.Completed.Movie.2025.mkv");
    let completed_payload = b"SYNTHETIC_LEGACY_COMPLETED_MKV_PAYLOAD_V1";
    std::fs::create_dir_all(&completed_save_path).expect("create legacy completed dir");
    std::fs::write(&completed_file_path, completed_payload)
        .expect("write legacy completed payload");

    let paused_held_path = tmp.0.join("downloads/usenet/tv/Legacy.Paused.Show.S01E05");
    let paused_part_path = paused_held_path.join(format!(
        ".monarr.{}.f0.Legacy.Paused.Show.S01E05.mkv.part",
        &hash_paused[..20]
    ));
    let paused_payload = b"SYNTHETIC_LEGACY_PAUSED_PART_PAYLOAD_V1";
    std::fs::create_dir_all(&paused_held_path).expect("create legacy paused held dir");
    std::fs::write(&paused_part_path, paused_payload).expect("write legacy paused partial payload");

    let initial_completed_file = capture_file_survival(&completed_file_path);
    let initial_paused_file = capture_file_survival(&paused_part_path);
    assert_eq!(initial_completed_file.bytes, completed_payload);
    assert_eq!(initial_paused_file.bytes, paused_payload);

    let initial_snapshot = {
        let db = Database::open(&db_path).expect("open isolated db");
        let ts = "2026-01-01T00:00:00Z";
        let tv_root = tmp.0.join("media/tv").to_string_lossy().to_string();
        let movie_root = tmp.0.join("media/movies").to_string_lossy().to_string();

        let cp_unknown = json!({
            "driver": "sabnzbd",
            "marker": "legacy-m-unknown",
            "provider_url": fake_provider_url,
            "remote_id": null,
            "info": {
                "id": hash_unknown,
                "info_hash": hash_unknown,
                "name": "Legacy.Unknown.Show.S01E02",
                "backend": "usenet",
                "instance_id": "sab-legacy",
                "state": "queued",
                "category": "tv",
                "added_at": "2026-01-01T00:00:30Z"
            }
        })
        .to_string();
        let cp_accepted = json!({
            "driver": "sabnzbd",
            "marker": "legacy-m-accepted",
            "provider_url": fake_provider_url,
            "remote_id": "SABnzbd_nzo_accepted",
            "info": {
                "id": hash_accepted,
                "info_hash": hash_accepted,
                "name": "Legacy.Accepted.Show.S01E03",
                "backend": "usenet",
                "instance_id": "sab-legacy",
                "state": "downloading",
                "category": "tv",
                "added_at": "2026-01-01T00:01:00Z"
            }
        })
        .to_string();
        let cp_completed = json!({
            "driver": "nzbget",
            "marker": "legacy-m-completed",
            "provider_url": fake_provider_url,
            "remote_id": "42",
            "info": {
                "id": hash_completed,
                "info_hash": hash_completed,
                "name": "Legacy.Completed.Movie.2025",
                "backend": "usenet",
                "instance_id": "nzbget-legacy",
                "state": "completed",
                "progress": 1.0,
                "category": "movies",
                "save_path": completed_save_path,
                "added_at": "2026-01-01T00:02:00Z"
            }
        })
        .to_string();
        let cp_paused = json!({
            "driver": "sabnzbd",
            "marker": "legacy-m-paused",
            "provider_url": fake_provider_url,
            "remote_id": "SABnzbd_nzo_paused",
            "info": {
                "id": hash_paused,
                "info_hash": hash_paused,
                "name": "Legacy.Paused.Show.S01E05",
                "backend": "usenet",
                "instance_id": "sab-legacy",
                "state": "paused",
                "category": "tv",
                "save_path": paused_held_path,
                "added_at": "2026-01-01T00:03:00Z"
            }
        })
        .to_string();
        let cp_legacy_derived = json!({
            "driver": "sabnzbd",
            "marker": "legacy-m-derived",
            "provider_url": fake_provider_url,
            "remote_id": "SABnzbd_nzo_derived",
            "info": {
                "id": hash_legacy_derived,
                "info_hash": hash_legacy_derived,
                "name": "Legacy.Derived.Show.S01E06",
                "backend": "usenet",
                "instance_id": "sab-legacy",
                "state": "downloading",
                "category": "tv",
                "added_at": "2026-01-01T00:04:00Z"
            }
        })
        .to_string();

        db.with_conn({
            let hash_unsent = hash_unsent.clone();
            let hash_unknown = hash_unknown.clone();
            let hash_accepted = hash_accepted.clone();
            let hash_completed = hash_completed.clone();
            let hash_paused = hash_paused.clone();
            let hash_legacy_derived = hash_legacy_derived.clone();
            move |conn| {
                let map_err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                let tx = conn.transaction().map_err(map_err)?;

                tx.execute(
                    "INSERT INTO catalog_items (
                        id, kind, title, year, external_id, monitored, quality_profile,
                        root_path, status, metadata_json, created_at, updated_at
                     ) VALUES (?1, 'tv', 'Legacy Show', 2025, NULL, 1, 'default', ?2, 'wanted', '{}', ?3, ?3)",
                    params!["cat-tv-legacy", tv_root, ts],
                )
                .map_err(map_err)?;
                tx.execute(
                    "INSERT INTO catalog_items (
                        id, kind, title, year, external_id, monitored, quality_profile,
                        root_path, status, metadata_json, created_at, updated_at
                     ) VALUES (?1, 'movie', 'Legacy Movie', 2025, NULL, 1, 'default', ?2, 'wanted', '{}', ?3, ?3)",
                    params!["cat-movie-legacy", movie_root, ts],
                )
                .map_err(map_err)?;

                // Seed non-native legacy usenet_jobs in unacknowledged (unsent + unknown),
                // accepted, completed, and paused states.
                tx.execute(
                    "INSERT INTO usenet_jobs (info_hash, instance_id, checkpoint, generation, manifest, removed, updated_at)
                     VALUES (?1, 'sab-legacy', NULL, NULL, NULL, 0, ?2)",
                    params![hash_unsent, ts],
                )
                .map_err(map_err)?;
                tx.execute(
                    "INSERT INTO usenet_jobs (info_hash, instance_id, checkpoint, generation, manifest, removed, updated_at)
                     VALUES (?1, 'sab-legacy', ?2, '2026-01-01T00:00:30Z', NULL, 0, ?3)",
                    params![hash_unknown, cp_unknown, ts],
                )
                .map_err(map_err)?;
                tx.execute(
                    "INSERT INTO usenet_jobs (info_hash, instance_id, checkpoint, generation, manifest, removed, updated_at)
                     VALUES (?1, 'sab-legacy', ?2, '2026-01-01T00:01:00Z', NULL, 0, ?3)",
                    params![hash_accepted, cp_accepted, ts],
                )
                .map_err(map_err)?;
                tx.execute(
                    "INSERT INTO usenet_jobs (info_hash, instance_id, checkpoint, generation, manifest, removed, updated_at)
                     VALUES (?1, 'nzbget-legacy', ?2, '2026-01-01T00:02:00Z', NULL, 0, ?3)",
                    params![hash_completed, cp_completed, ts],
                )
                .map_err(map_err)?;
                tx.execute(
                    "INSERT INTO usenet_jobs (info_hash, instance_id, checkpoint, generation, manifest, removed, updated_at)
                     VALUES (?1, 'sab-legacy', ?2, '2026-01-01T00:03:00Z', NULL, 0, ?3)",
                    params![hash_paused, cp_paused, ts],
                )
                .map_err(map_err)?;
                tx.execute(
                    "INSERT INTO usenet_jobs (info_hash, instance_id, checkpoint, generation, manifest, removed, updated_at)
                     VALUES (?1, 'sab-legacy', ?2, '2026-01-01T00:04:00Z', NULL, 0, ?3)",
                    params![hash_legacy_derived, cp_legacy_derived, ts],
                )
                .map_err(map_err)?;

                // Seed corresponding transfer_bindings and external_usenet_submissions rows.
                for (bind_id, ih, cat_id, title, b_state) in [
                    ("bind-legacy-unsent", &hash_unsent, "cat-tv-legacy", "Legacy.Unsent.Show.S01E01", "snatched"),
                    ("bind-legacy-unknown", &hash_unknown, "cat-tv-legacy", "Legacy.Unknown.Show.S01E02", "snatched"),
                    ("bind-legacy-accepted", &hash_accepted, "cat-tv-legacy", "Legacy.Accepted.Show.S01E03", "downloading"),
                    ("bind-legacy-completed", &hash_completed, "cat-movie-legacy", "Legacy.Completed.Movie.2025", "ready_to_import"),
                    ("bind-legacy-paused", &hash_paused, "cat-tv-legacy", "Legacy.Paused.Show.S01E05", "downloading"),
                    ("bind-legacy-derived", &hash_legacy_derived, "cat-tv-legacy", "Legacy.Derived.Show.S01E06", "downloading"),
                ] {
                    tx.execute(
                        "INSERT INTO transfer_bindings (
                            id, info_hash, catalog_item_id, node_ids_json, indexer_id,
                            release_title, grab_score, grab_cf_score, grab_explanation_json, state,
                            hnr_protected, blocklisted, blocklist_reason, created_at, updated_at, attempt_id
                         ) VALUES (?1, ?2, ?3, '[]', 'idx-nzb', ?4, 100, 0, '{}', ?5, 0, 0, NULL, ?6, ?6, '')",
                        params![bind_id, ih, cat_id, title, b_state, ts],
                    )
                    .map_err(map_err)?;
                }

                tx.execute(
                    "INSERT INTO external_usenet_submissions
                        (instance_id, info_hash, generation, binding_id, driver, marker, category, remote_id, state, updated_at)
                     VALUES
                        ('sab-legacy', ?1, '', 'bind-legacy-unsent', 'sabnzbd', 'legacy-m-unsent', 'tv', NULL, 'unsent', ?6),
                        ('sab-legacy', ?2, '2026-01-01T00:00:30Z', 'bind-legacy-unknown', 'sabnzbd', 'legacy-m-unknown', 'tv', NULL, 'unknown', ?6),
                        ('sab-legacy', ?3, '2026-01-01T00:01:00Z', 'bind-legacy-accepted', 'sabnzbd', 'legacy-m-accepted', 'tv', 'SABnzbd_nzo_accepted', 'accepted', ?6),
                        ('nzbget-legacy', ?4, '2026-01-01T00:02:00Z', 'bind-legacy-completed', 'nzbget', 'legacy-m-completed', 'movies', '42', 'accepted', ?6),
                        ('sab-legacy', ?5, '2026-01-01T00:03:00Z', 'bind-legacy-paused', 'sabnzbd', 'legacy-m-paused', 'tv', 'SABnzbd_nzo_paused', 'accepted', ?6),
                        ('sab-legacy', ?7, '2026-01-01T00:04:00Z', 'bind-legacy-derived', 'sabnzbd', 'legacy-m-derived', 'tv', 'SABnzbd_nzo_derived', 'accepted', ?6)",
                    params![hash_unsent, hash_unknown, hash_accepted, hash_completed, hash_paused, ts, hash_legacy_derived],
                )
                .map_err(map_err)?;

                tx.commit().map_err(map_err)?;
                Ok(())
            }
        })
        .await
        .expect("seed legacy usenet db");

        capture_db_snapshot(&db).await
    };

    let build_native_cfg = || {
        let mut cfg = test_monarr_config(&tmp.0);
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.usenet = true;
        cfg.usenet.download_dir = tmp.0.join("downloads/usenet");
        cfg.usenet.default_instance = None;
        cfg.usenet.queues.push(UsenetQueueConfig {
            id: "sab-legacy".into(),
            enabled: false,
            driver: UsenetQueueDriver::Sabnzbd,
            url: fake_provider_url.clone(),
            api_key: Some(SecretString::new("retired-sab-key")),
            ..Default::default()
        });
        cfg.web.usenet_compat.enabled = true;
        cfg.web.usenet_compat.writable = true;
        cfg.web.usenet_compat.categories = vec!["tv".into(), "movies".into()];
        cfg
    };

    // Boot 1: native-only runtime must leave all legacy rows inert.
    {
        let rt = MonarrRuntime::build(build_native_cfg())
            .await
            .expect("boot 1 native-only runtime");
        assert!(rt
            .list_transfers()
            .await
            .expect("list_transfers")
            .is_empty());
        let status = rt.status_json().await.expect("status_json");
        assert_eq!(status["usenet"]["external_instances"], json!([]));
        assert_eq!(capture_db_snapshot(&rt.db).await, initial_snapshot);
        assert_eq!(provider_hits.load(Ordering::SeqCst), 0);
        rt.shutdown(Duration::from_secs(3)).await;
    }
    assert_eq!(
        capture_file_survival(&completed_file_path),
        initial_completed_file
    );
    assert_eq!(
        capture_file_survival(&paused_part_path),
        initial_paused_file
    );
    assert!(!tmp.0.join("media/tv").exists());
    assert!(!tmp.0.join("media/movies").exists());

    // Boot 2: reopen runtime and exercise late completion, retry/collision, and stale owner controls.
    {
        let rt = MonarrRuntime::build(build_native_cfg())
            .await
            .expect("boot 2 reopen native-only runtime");
        let mut events_rx = rt.events.subscribe();

        // 1. Late completion notifications + recovery reconciliation must not import or transition legacy jobs.
        for (ih, name, save_path) in [
            (
                &hash_completed,
                "Legacy.Completed.Movie.2025",
                completed_save_path.clone(),
            ),
            (
                &hash_accepted,
                "Legacy.Accepted.Show.S01E03",
                tmp.0
                    .join("downloads/usenet/tv/Legacy.Accepted.Show.S01E03"),
            ),
            (
                &hash_legacy_derived,
                "Legacy.Derived.Show.S01E06",
                tmp.0.join("downloads/usenet/tv/Legacy.Derived.Show.S01E06"),
            ),
        ] {
            rt.events.publish(MonarrEvent::TransferCompleted {
                info_hash: ih.clone(),
                name: name.to_string(),
                backend: TransferBackendKind::Usenet,
                save_path,
                at: Utc::now(),
            });
            assert!(
                matches!(
                    rt.db.usenet_import(ih).await.expect("usenet_import"),
                    UsenetImport::Pending
                ),
                "legacy job {ih} must never resolve as UsenetImport::Ready"
            );
        }
        #[cfg(feature = "media-library")]
        {
            let imported = rt
                .media
                .reconcile_pending_imports(None)
                .await
                .expect("reconcile_pending_imports");
            assert_eq!(imported, 0);
        }

        // 2. Retrying / re-submitting NZBs with legacy info_hashes must be rejected without
        //    creating a new native transfer or falling back.
        for (label, nzb) in [
            ("unsent", &nzb_unsent),
            ("unknown", &nzb_unknown),
            ("accepted", &nzb_accepted),
            ("completed", &nzb_completed),
            ("paused", &nzb_paused),
        ] {
            let mut req = AddTransferRequest::from_source(TransferSource::NzbBytes(nzb.clone()));
            req.category = Some("tv".into());
            let err = rt
                .add_transfer(req)
                .await
                .expect_err(&format!("retry add_transfer for legacy {label} must fail"));
            assert!(matches!(err, MonarrError::Policy(_)), "{label}: {err:?}");
        }
        assert_eq!(
            capture_file_survival(&completed_file_path),
            initial_completed_file
        );
        assert_eq!(
            capture_file_survival(&paused_part_path),
            initial_paused_file
        );

        // Direct intent collision against both forced-collision and legacy-derived info_hashes must be rejected.
        for (bind_id, ih, title) in [
            (
                "bind-collision-1",
                &hash_accepted,
                "Legacy.Accepted.Show.S01E03",
            ),
            (
                "bind-collision-derived",
                &hash_legacy_derived,
                "Legacy.Derived.Show.S01E06",
            ),
        ] {
            let collision_binding = TransferBinding {
                id: bind_id.into(),
                info_hash: ih.clone(),
                catalog_item_id: "cat-tv-legacy".into(),
                node_ids: Vec::new(),
                indexer_id: Some("idx-nzb".into()),
                release_title: title.into(),
                grab_score: Some(100),
                grab_cf_score: 0,
                grab_explanation: json!({}),
                state: TransferBindingState::Snatched,
                hnr_protected: false,
                blocklisted: false,
                blocklist_reason: None,
                created_at: Utc::now(),
                updated_at: Utc::now(),
            };
            let intent_err = rt
                .db
                .bind_usenet_intent("usenet", &collision_binding)
                .await
                .expect_err("bind_usenet_intent must reject active legacy collision");
            assert!(
                matches!(intent_err, MonarrError::Policy(_)),
                "{intent_err:?}"
            );
        }

        // 3. Stale owner controls across ControlPlane surfaces must fail or no-op without mutating rows.
        for ih in [
            &hash_unsent,
            &hash_unknown,
            &hash_accepted,
            &hash_completed,
            &hash_paused,
            &hash_legacy_derived,
        ] {
            for action in [
                TransferAction::Pause,
                TransferAction::Resume,
                TransferAction::Recheck,
            ] {
                let err = rt
                    .control_transfer(ih, action, DeletePolicy::TorrentOnly)
                    .await
                    .expect_err("stale control_transfer on legacy hash must fail");
                assert!(matches!(err, MonarrError::NotFound(_)), "{err:?}");
            }

            // Remove on a non-present native backend must not delete historical legacy DB rows.
            let _ = rt
                .control_transfer(ih, TransferAction::Remove, DeletePolicy::TorrentOnly)
                .await;

            let inspect_err = rt
                .inspect_transfer(ih)
                .await
                .expect_err("inspect_transfer on legacy hash must fail");
            assert!(
                matches!(inspect_err, MonarrError::NotFound(_)),
                "{inspect_err:?}"
            );

            let legacy_inst_err = rt
                .usenet_job("sab-legacy", ih, None)
                .await
                .expect_err("usenet_job on retired instance must fail");
            assert!(
                matches!(legacy_inst_err, MonarrError::NotFound(_)),
                "{legacy_inst_err:?}"
            );

            let native_inst_err = rt
                .usenet_job("usenet", ih, None)
                .await
                .expect_err("usenet_job on native instance must not see legacy hash");
            assert!(
                matches!(native_inst_err, MonarrError::NotFound(_)),
                "{native_inst_err:?}"
            );

            let edit_err = rt
                .usenet_job(
                    "usenet",
                    ih,
                    Some(UsenetJobEdit {
                        generation: Utc::now(),
                        remote_id: None,
                        operation: UsenetJobOperation::Schedule {
                            priority: 1,
                            resume_at: None,
                        },
                    }),
                )
                .await
                .expect_err("usenet_job edit on legacy hash must fail");
            assert!(matches!(edit_err, MonarrError::NotFound(_)), "{edit_err:?}");
        }

        let compat_cfg = rt.config.read().await.web.usenet_compat.clone();
        let sab_list = rt
            .usenet_queue(
                UsenetQueueDriver::Sabnzbd,
                UsenetQueueCommand::List {
                    history: false,
                    start: 0,
                    limit: 50,
                    filters: Default::default(),
                },
                &compat_cfg,
            )
            .await
            .expect("sabnzbd compat list");
        assert_eq!(sab_list["queue"]["slots"], json!([]));

        // 4. Verify zero publications, zero native transfers, zero provider hits, and exact DB preservation.
        tokio::task::yield_now().await;
        while let Ok(ev) = events_rx.try_recv() {
            assert!(
                !matches!(
                    ev,
                    MonarrEvent::FileImported { .. }
                        | MonarrEvent::TransferBound { .. }
                        | MonarrEvent::TransferAttemptReady { .. }
                ),
                "unexpected publication event for retired legacy usenet state: {ev:?}"
            );
        }

        assert!(rt
            .list_transfers()
            .await
            .expect("list_transfers")
            .is_empty());
        assert_eq!(provider_hits.load(Ordering::SeqCst), 0);
        assert_eq!(capture_db_snapshot(&rt.db).await, initial_snapshot);

        rt.shutdown(Duration::from_secs(3)).await;
    }
    assert_eq!(
        capture_file_survival(&completed_file_path),
        initial_completed_file
    );
    assert_eq!(
        capture_file_survival(&paused_part_path),
        initial_paused_file
    );
    assert!(!tmp.0.join("media/tv").exists());
    assert!(!tmp.0.join("media/movies").exists());

    provider_stop.cancel();
}

#[tokio::test]
async fn retired_usenet_persisted_kv_backends_refuse_boot_without_fallback_or_writes() {
    let (fake_provider_url, provider_hits, provider_stop) = spawn_fake_provider().await;

    for (key, bad_val, usenet_enabled, base_default, secret_token) in [
        (
            "clients:default_backend",
            json!("sabnzbd"),
            false,
            TransferBackendKind::Qbittorrent,
            "sabnzbd",
        ),
        (
            "clients:default_backend",
            json!(" NzbGet "),
            true,
            TransferBackendKind::Usenet,
            "nzbget",
        ),
        (
            "clients:tracker_routes",
            json!({
                "secret-tracker.example": "sabnzbd",
                "bt.example": "qbittorrent"
            }),
            true,
            TransferBackendKind::Qbittorrent,
            "secret-tracker.example",
        ),
        (
            "clients:tracker_routes",
            json!({
                "secret-tracker-2.example": "nzbget"
            }),
            false,
            TransferBackendKind::Usenet,
            "secret-tracker-2.example",
        ),
    ] {
        let tmp = TempDirGuard::new("monarr-retired-usenet-kv");
        let db_path = tmp.0.join("monarr.db");
        {
            let db = Database::open(&db_path).expect("open isolated db");
            db.set_kv(key, &bad_val).await.expect("seed legacy kv");
        }

        let mut cfg = test_monarr_config(&tmp.0);
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        cfg.modules.usenet = usenet_enabled;
        cfg.clients.default_backend = base_default;
        cfg.usenet.queues.push(UsenetQueueConfig {
            id: "sab-disabled".into(),
            enabled: false,
            driver: UsenetQueueDriver::Sabnzbd,
            url: fake_provider_url.clone(),
            ..Default::default()
        });

        let err = match MonarrRuntime::build(cfg).await {
            Ok(_) => panic!("persisted {key} with retired alias must refuse boot"),
            Err(e) => e,
        };
        assert!(matches!(err, MonarrError::Config(_)), "{err:?}");
        let msg = err.to_string();
        assert!(!msg.to_ascii_lowercase().contains("sabnzbd"), "{msg}");
        assert!(!msg.to_ascii_lowercase().contains("nzbget"), "{msg}");
        assert!(!msg.contains(secret_token), "{msg}");

        let db = Database::open(&db_path).expect("reopen isolated db");
        assert_eq!(db.get_kv(key).await.expect("read kv"), Some(bad_val));
    }

    assert_eq!(provider_hits.load(Ordering::SeqCst), 0);
    provider_stop.cancel();
}

#[tokio::test]
async fn retired_usenet_persisted_overlay_refuses_retired_backends_and_enabled_queues_without_fallback(
) {
    let (fake_provider_url, provider_hits, provider_stop) = spawn_fake_provider().await;

    for (label, overlay, usenet_enabled, leaked_tokens) in [
        (
            "overlay_default_backend_sabnzbd",
            json!({
                "clients": {
                    "default_backend": "sabnzbd"
                }
            }),
            false,
            vec!["sabnzbd"],
        ),
        (
            "overlay_tracker_route_nzbget",
            json!({
                "clients": {
                    "tracker_routes": {
                        "secret-overlay-tracker.example": "nzbget"
                    }
                }
            }),
            true,
            vec!["secret-overlay-tracker.example", "nzbget"],
        ),
        (
            "overlay_enabled_legacy_queue",
            json!({
                "usenet": {
                    "queues": [{
                        "id": "sab-overlay-secret",
                        "enabled": true,
                        "driver": "sabnzbd",
                        "url": fake_provider_url.clone(),
                        "username": "overlayuser",
                        "password": "overlay-secret-password-888",
                        "api_key": "overlay-secret-api-key-999"
                    }]
                }
            }),
            true,
            vec![
                "sab-overlay-secret",
                "overlayuser",
                "overlay-secret-password-888",
                "overlay-secret-api-key-999",
            ],
        ),
        (
            "overlay_non_native_default_instance",
            json!({
                "usenet": {
                    "default_instance": "sab-overlay-default"
                }
            }),
            true,
            vec!["sab-overlay-default"],
        ),
    ] {
        let tmp = TempDirGuard::new("monarr-retired-usenet-overlay");
        let db_path = tmp.0.join("monarr.db");
        {
            let db = Database::open(&db_path).expect("open isolated db");
            db.set_kv("runtime:config_overlay", &overlay)
                .await
                .expect("seed runtime:config_overlay");
        }

        let mut cfg = test_monarr_config(&tmp.0);
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        cfg.modules.usenet = usenet_enabled;

        let err = match MonarrRuntime::build(cfg).await {
            Ok(_) => panic!("{label}: persisted runtime:config_overlay must refuse boot"),
            Err(e) => e,
        };
        assert!(matches!(err, MonarrError::Config(_)), "{label}: {err:?}");
        let msg = err.to_string();
        for tok in leaked_tokens {
            assert!(!msg.contains(tok), "{label}: leaked '{tok}' in '{msg}'");
        }

        let db = Database::open(&db_path).expect("reopen isolated db");
        assert_eq!(
            db.get_kv("runtime:config_overlay")
                .await
                .expect("read overlay"),
            Some(overlay)
        );
    }

    assert_eq!(provider_hits.load(Ordering::SeqCst), 0);
    provider_stop.cancel();
}

#[tokio::test]
async fn retired_usenet_persisted_disabled_queue_overlay_and_native_kv_reopen_cleanly() {
    let tmp = TempDirGuard::new("monarr-retired-usenet-reopen");
    let db_path = tmp.0.join("monarr.db");
    let (fake_provider_url, provider_hits, provider_stop) = spawn_fake_provider().await;

    let overlay = json!({
        "usenet": {
            "default_instance": "usenet",
            "queues": [{
                "id": "sab-legacy-disabled",
                "enabled": false,
                "driver": "sabnzbd",
                "url": fake_provider_url
            }]
        }
    });
    let default_backend = json!("usenet");
    let tracker_routes = json!({
        "nzb-tracker.example": "usenet",
        "bt-tracker.example": "qbittorrent"
    });

    {
        let db = Database::open(&db_path).expect("open isolated db");
        db.set_kv("runtime:config_overlay", &overlay)
            .await
            .expect("seed disabled queue overlay");
        db.set_kv("clients:default_backend", &default_backend)
            .await
            .expect("seed native default_backend");
        db.set_kv("clients:tracker_routes", &tracker_routes)
            .await
            .expect("seed native tracker_routes");
    }

    let build_cfg = || {
        let mut cfg = test_monarr_config(&tmp.0);
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        cfg.modules.usenet = true;
        cfg
    };

    for boot_idx in [1, 2] {
        let rt = MonarrRuntime::build(build_cfg()).await.unwrap_or_else(|e| {
            panic!("boot {boot_idx} with inert disabled queue must succeed: {e}")
        });
        {
            let cfg = rt.config.read().await;
            assert_eq!(cfg.clients.default_backend, TransferBackendKind::Usenet);
            assert_eq!(
                cfg.clients.tracker_routes.get("nzb-tracker.example"),
                Some(&TransferBackendKind::Usenet)
            );
            assert_eq!(
                cfg.clients.tracker_routes.get("bt-tracker.example"),
                Some(&TransferBackendKind::Qbittorrent)
            );
            assert_eq!(cfg.usenet.queues.len(), 1);
            assert!(!cfg.usenet.queues[0].enabled);
        }
        let status = rt.status_json().await.expect("status_json");
        assert_eq!(status["usenet"]["external_instances"], json!([]));
        assert_eq!(
            rt.db
                .get_kv("runtime:config_overlay")
                .await
                .expect("read overlay"),
            Some(overlay.clone())
        );
        assert_eq!(
            rt.db
                .get_kv("clients:default_backend")
                .await
                .expect("read default_backend"),
            Some(default_backend.clone())
        );
        assert_eq!(
            rt.db
                .get_kv("clients:tracker_routes")
                .await
                .expect("read tracker_routes"),
            Some(tracker_routes.clone())
        );
        assert_eq!(provider_hits.load(Ordering::SeqCst), 0);
        rt.shutdown(Duration::from_secs(2)).await;
    }

    provider_stop.cancel();
}
