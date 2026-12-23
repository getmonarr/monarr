use super::*;
use monarr_core::{MonarrError, Result, TransferAttemptRef, TransferInfo};
use monarr_kernel::{AdmissionKind, ContainerMemoryBudget, SharedAdmissionController, MIB};
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Barrier;

pub(super) struct ContendingSeedSpec {
    pub(super) db: Database,
    pub(super) manager: MediaManager,
    #[allow(dead_code)]
    pub(super) router: TransferRouter,
    #[allow(dead_code)]
    pub(super) events: EventBus,
    #[allow(dead_code)]
    pub(super) root: PathBuf,
    pub(super) dl_primary: PathBuf,
    #[allow(dead_code)]
    pub(super) dl_mirror: PathBuf,
    pub(super) pack_hash: &'static str,
    #[allow(dead_code)]
    pub(super) sibling_hash: &'static str,
    pub(super) gen1_ref: TransferAttemptRef,
    pub(super) gen1_job_id: String,
    pub(super) gen1_info: TransferInfo,
    pub(super) e01_media_id: String,
    #[allow(dead_code)]
    pub(super) e01_name: &'static str,
    #[allow(dead_code)]
    pub(super) e02_name: &'static str,
    pub(super) e01_bytes: &'static [u8],
    #[allow(dead_code)]
    pub(super) e02_bytes: &'static [u8],
    pub(super) e01_expected_dev_ino: (u64, u64),
}

fn assert_all_r01_permits_released(admission: &SharedAdmissionController) {
    let snap = admission.snapshot();
    assert_eq!(snap.heavy_capacity, 1);
    assert_eq!(snap.medium_capacity, 1);
    assert_eq!((snap.heavy_waiting, snap.medium_waiting), (0, 0));
    assert_eq!((snap.heavy_available, snap.medium_available), (1, 1));
    assert_eq!(snap.ffmpeg_available, 1);
    assert_eq!(snap.torrent_verify_available, 1);
    assert_eq!(snap.disk_probe_available, 2);
    assert_eq!(snap.inode_walk_available, 1);
    assert_eq!(snap.db_maintenance_available, 1);
}

async fn await_task_with_timeout(
    name: &str,
    handle: tokio::task::JoinHandle<Result<()>>,
) -> Result<()> {
    let joined = tokio::time::timeout(Duration::from_secs(15), handle)
        .await
        .map_err(|_| MonarrError::Internal(format!("{name} timed out")))?;
    joined.map_err(|e| MonarrError::Internal(format!("{name} panicked: {e}")))?
}

pub(super) async fn race_contending_observations_and_late_removal(
    spec: ContendingSeedSpec,
) -> Result<()> {
    let admission =
        SharedAdmissionController::new(&ContainerMemoryBudget::from_cgroup_limit(Some(256 * MIB)));
    admission.set_simulated_rss_bytes(Some(16 * MIB));
    assert_all_r01_permits_released(&admission);

    // Hold a verified R09 range read open before and across the concurrent race.
    let (verified_entry, mut verified_file) = spec
        .db
        .open_verified_media_file(&spec.e01_media_id)
        .await?
        .ok_or_else(|| {
            MonarrError::NotFound("missing verified E01 media file for R09 range read".into())
        })?;
    assert_eq!(verified_entry.id, spec.e01_media_id);
    assert_eq!(
        (verified_entry.dev, verified_entry.ino),
        spec.e01_expected_dev_ino
    );
    assert_eq!(verified_entry.size_bytes, spec.e01_bytes.len() as u64);

    let mut head_buf = [0u8; 5];
    verified_file.seek(SeekFrom::Start(0))?;
    verified_file.read_exact(&mut head_buf)?;
    assert_eq!(&head_buf, &spec.e01_bytes[..5]);

    #[cfg(all(feature = "mediaserver", feature = "web"))]
    let live_http_range = {
        let mut cfg = test_monarr_config(&spec.root);
        cfg.media.tv_root = spec.root.join("tv");
        cfg.media.movie_root = spec.root.join("movies");
        cfg.storage.media_roots = vec![cfg.media.tv_root.clone()];
        cfg.web.auth_bypass_local_lan = false;
        let key = "p04d-r09-range-test";
        cfg.web.auth_token = Some(key.into());
        cfg.web.assistant_url = Some("http://127.0.0.1:9".into());

        let mediaserver = MediaServerEngine::new(cfg.mediaserver.clone(), spec.db.clone())
            .with_user_token("p04d-r09-user", key)
            .with_allowed_media_roots(vec![cfg.media.tv_root.clone()]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let web = WebServerModule::new(
            WebAppState {
                cfg: cfg.web.clone(),
                control: Arc::new(R09MediaControlPlane),
                mcp: None,
                events: spec.events.clone(),
            },
            Some(mediaserver.router()),
        )
        .with_listener(Some(listener));
        let web_cancel = CancellationToken::new();
        let web_token = web_cancel.clone();
        let web_task = tokio::spawn(async move { monarr_core::Module::run(&web, web_token).await });

        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|e| MonarrError::Internal(format!("build R09 http client: {e}")))?;
        let stream_url = format!("http://{addr}/media/Videos/{}/stream", spec.e01_media_id);
        let resp = http
            .get(&stream_url)
            .bearer_auth(key)
            .header("Range", "bytes=5-11")
            .send()
            .await
            .map_err(|e| MonarrError::Internal(format!("R09 range request failed: {e}")))?;
        assert_eq!(resp.status().as_u16(), 206);
        assert_eq!(
            resp.headers()
                .get("content-range")
                .and_then(|v| v.to_str().ok()),
            Some(format!("bytes 5-11/{}", spec.e01_bytes.len()).as_str())
        );
        (web_cancel, web_task, http, stream_url, key, resp)
    };

    // Pre-occupy both R01 tiers so contenders wait/release through the shared controller.
    let initial_heavy = admission
        .try_acquire(AdmissionKind::OfflineTranscode)
        .ok_or_else(|| MonarrError::Internal("expected initial heavy R01 permit".into()))?;
    let initial_medium = admission
        .try_acquire(AdmissionKind::InodeWalk)
        .ok_or_else(|| MonarrError::Internal("expected initial medium R01 permit".into()))?;

    let participant_count =
        2usize + usize::from(cfg!(feature = "guardian")) + usize::from(cfg!(feature = "crossseed"));
    let barrier = Arc::new(Barrier::new(participant_count));

    let r01_task = tokio::spawn({
        let admission = admission.clone();
        let barrier = Arc::clone(&barrier);
        async move {
            barrier.wait().await;
            drop(initial_heavy);
            drop(initial_medium);
            let ffmpeg = admission.acquire_ffmpeg().await?;
            let db_maint = admission.acquire(AdmissionKind::DbMaintenance).await?;
            drop((ffmpeg, db_maint));
            Ok(())
        }
    });

    let obsolete_task = tokio::spawn({
        let db = spec.db.clone();
        let manager = spec.manager.clone();
        let gen1_ref = spec.gen1_ref.clone();
        let gen1_job_id = spec.gen1_job_id.clone();
        let gen1_info = spec.gen1_info.clone();
        let dl_primary = spec.dl_primary.clone();
        let pack_hash = spec.pack_hash;
        let barrier = Arc::clone(&barrier);
        async move {
            barrier.wait().await;
            let (rem_res, acc_res, comp_res, proc_res) = tokio::join!(
                db.confirm_torrent_removal(&gen1_ref),
                db.accept_torrent(&gen1_job_id, &gen1_info),
                manager.complete_transfer_attempt(&gen1_ref),
                manager.process_completed_transfer(pack_hash, &dl_primary),
            );
            assert!(
                rem_res.is_err(),
                "obsolete gen1 removal unexpectedly succeeded"
            );
            assert!(
                acc_res.is_err(),
                "obsolete gen1 accept unexpectedly succeeded"
            );
            assert!(
                comp_res.is_err(),
                "obsolete gen1 completion unexpectedly succeeded"
            );
            assert!(
                proc_res.is_err(),
                "ambiguous pack completion unexpectedly succeeded"
            );
            Ok(())
        }
    });

    #[cfg(feature = "guardian")]
    let guardian_task = tokio::spawn({
        let admission = admission.clone();
        let db = spec.db.clone();
        let router = spec.router.clone();
        let events = spec.events.clone();
        let dl_primary = spec.dl_primary.clone();
        let dl_mirror = spec.dl_mirror.clone();
        let pack_hash = spec.pack_hash;
        let sibling_hash = spec.sibling_hash;
        let barrier = Arc::clone(&barrier);
        async move {
            use monarr_core::config::{CleanuperrConfig, GuardianConfig, MutationPolicy};
            use monarr_guardian::{CleanuperrRunner, GuardianEngine};

            barrier.wait().await;
            let _permit = admission.acquire(AdmissionKind::TorrentVerify).await?;

            let guardian_cfg = GuardianConfig {
                dry_run: true,
                lock_dry_run: true,
                prune_unregistered: true,
                ..Default::default()
            };
            let guardian = GuardianEngine::new(
                guardian_cfg,
                vec![dl_primary, dl_mirror],
                db.clone(),
                router.clone(),
                events.clone(),
            );
            let audit = guardian.audit_fresh().await?;
            assert_eq!(audit.total_transfers, 3);
            // Guardian only accepts seeder counts from qBittorrent, so both finished
            // Transmission copies stay protected along with the paused sibling.
            assert_eq!(audit.protected_hnr_count, 3);
            assert_eq!(audit.eligible_prune_count, 0);
            let copies: Vec<_> = audit
                .entries
                .iter()
                .filter(|e| e.info_hash == pack_hash)
                .map(|e| (e.reason.as_str(), e.recommended_action.as_str()))
                .collect();
            assert_eq!(
                copies,
                [("Tracker confirmation unavailable", "keep_seeding"); 2]
            );
            let prune = guardian.prune(Some(true), None).await?;
            assert!(prune.dry_run);
            let proposed_prunes: Vec<String> = prune
                .items
                .iter()
                .map(|item| format!("{}: {}", item.info_hash, item.reason))
                .collect();
            assert!(
                prune.pruned.is_empty() && prune.items.is_empty(),
                "expected no proposed prunes for protected hashes; pruned={:?}, items={proposed_prunes:?}, skipped={:?}",
                prune.pruned,
                prune.skipped
            );
            assert!(
                prune
                    .skipped
                    .iter()
                    .any(|s| s.contains(pack_hash) && s.contains("ambiguous")),
                "expected mirrored hash ambiguity skip: {:?}",
                prune.skipped
            );
            assert!(
                prune
                    .skipped
                    .iter()
                    .any(|s| s.contains(sibling_hash) && s.contains("HnR")),
                "expected paused sibling HnR skip: {:?}",
                prune.skipped
            );

            let cleanuperr = CleanuperrRunner::new(
                guardian,
                db,
                router,
                events,
                CleanuperrConfig {
                    dry_run: true,
                    ..Default::default()
                },
                MutationPolicy::default(),
            );
            let summary = cleanuperr.run_once(Some(true)).await?;
            assert!(summary.dry_run);
            assert_eq!(summary.removed_count, 0);
            assert_eq!(summary.quarantined_count, 0);
            Ok(())
        }
    });

    #[cfg(feature = "crossseed")]
    let crossseed_task = tokio::spawn({
        let admission = admission.clone();
        let db = spec.db.clone();
        let router = spec.router.clone();
        let events = spec.events.clone();
        let cross_bytes = build_bencoded_v1_torrent(
            "https://cross.example/announce",
            "Night.Ferry.S01",
            &[
                (spec.e01_name, spec.e01_bytes),
                (spec.e02_name, spec.e02_bytes),
            ],
        );
        let barrier = Arc::clone(&barrier);
        async move {
            use monarr_core::config::CrossSeedConfig;
            use monarr_crossseed::CrossSeedEngine;

            barrier.wait().await;
            let _permit = admission.acquire(AdmissionKind::DiskProbe).await?;

            let crossseed = CrossSeedEngine::new(
                CrossSeedConfig {
                    dry_run: true,
                    ..Default::default()
                },
                db.clone(),
                StorageEngine::new(db),
                router,
                events,
            );
            let report = crossseed.try_match_and_inject(&cross_bytes, true).await?;
            assert!(!report.injected);
            Ok(())
        }
    });

    await_task_with_timeout("r01_pressure_task", r01_task).await?;
    await_task_with_timeout("obsolete_gen1_task", obsolete_task).await?;
    #[cfg(feature = "guardian")]
    await_task_with_timeout("guardian_dry_run_task", guardian_task).await?;
    #[cfg(feature = "crossseed")]
    await_task_with_timeout("crossseed_dry_run_task", crossseed_task).await?;

    assert_all_r01_permits_released(&admission);

    // Complete the held R09 verified range read after the race and confirm exact bytes & inode.
    let mut mid_buf = [0u8; 7];
    verified_file.read_exact(&mut mid_buf)?;
    assert_eq!(&mid_buf, &spec.e01_bytes[5..12]);
    let meta = verified_file.metadata()?;
    assert_eq!(meta.len(), spec.e01_bytes.len() as u64);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        assert_eq!((meta.dev(), meta.ino()), spec.e01_expected_dev_ino);
    }
    drop(verified_file);

    #[cfg(all(feature = "mediaserver", feature = "web"))]
    {
        let (web_cancel, web_task, http, stream_url, key, resp) = live_http_range;
        let part = resp
            .bytes()
            .await
            .map_err(|e| MonarrError::Internal(format!("read R09 range body: {e}")))?;
        assert_eq!(part.as_ref(), &spec.e01_bytes[5..=11]);

        let post = http
            .get(&stream_url)
            .bearer_auth(key)
            .header("Range", "bytes=0-4")
            .send()
            .await
            .map_err(|e| MonarrError::Internal(format!("post-race R09 range request: {e}")))?;
        assert_eq!(post.status().as_u16(), 206);
        assert_eq!(
            post.headers()
                .get("content-range")
                .and_then(|v| v.to_str().ok()),
            Some(format!("bytes 0-4/{}", spec.e01_bytes.len()).as_str())
        );
        let post_bytes = post
            .bytes()
            .await
            .map_err(|e| MonarrError::Internal(format!("read post-race R09 body: {e}")))?;
        assert_eq!(post_bytes.as_ref(), &spec.e01_bytes[0..=4]);

        drop(http);
        web_cancel.cancel();
        tokio::time::timeout(Duration::from_secs(5), web_task)
            .await
            .map_err(|_| MonarrError::Internal("R09 web server shutdown timed out".into()))?
            .map_err(|e| MonarrError::Internal(format!("R09 web server panicked: {e}")))??;
    }

    Ok(())
}

#[tokio::test]
async fn r01_shared_pressure_and_r09_verified_range_read_coordinate_without_leaking_permits(
) -> Result<()> {
    let tmp = TempDirGuard::new("monarr-p04d-r01-r09-reg");
    let root = tmp.0.canonicalize()?;
    let tv_root = root.join("tv");
    fs::create_dir_all(&tv_root)?;
    let media_path = tv_root.join("Night.Ferry.S01E01.mkv");
    let payload = b"0123456789abcdef";
    fs::write(&media_path, payload)?;
    let media_id = StorageEngine::inspect_file(&media_path)?;

    let db = Database::open(&root.join("reg.db"))?;
    let now = chrono::Utc::now();
    db.upsert_catalog_item(&CatalogItem {
        id: "item-1".into(),
        kind: MediaKind::Tv,
        title: "Night Ferry".into(),
        year: Some(2024),
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: tv_root,
        status: "available".into(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    })
    .await?;
    let media_file_id = db
        .insert_media_file(&monarr_db::MediaFileEntry {
            id: "mf-1".into(),
            catalog_item_id: "item-1".into(),
            path: media_path,
            size_bytes: payload.len() as u64,
            dev: media_id.dev,
            ino: media_id.ino,
            quality_label: "1080p".into(),
            score: 0,
            source_info_hash: None,
            imported_at: now,
        })
        .await?;

    let admission =
        SharedAdmissionController::new(&ContainerMemoryBudget::from_cgroup_limit(Some(256 * MIB)));
    admission.set_simulated_rss_bytes(Some(16 * MIB));
    let (entry, mut handle) = db
        .open_verified_media_file(&media_file_id)
        .await?
        .ok_or_else(|| MonarrError::NotFound("missing verified media file".into()))?;
    assert_eq!(entry.id, media_file_id);
    assert_eq!((entry.dev, entry.ino), (media_id.dev, media_id.ino));
    let mut head = [0u8; 4];
    handle.seek(SeekFrom::Start(0))?;
    handle.read_exact(&mut head)?;
    assert_eq!(&head, &payload[..4]);

    let held_heavy = admission
        .try_acquire(AdmissionKind::OfflineTranscode)
        .ok_or_else(|| MonarrError::Internal("expected heavy R01 permit".into()))?;
    let held_medium = admission
        .try_acquire(AdmissionKind::InodeWalk)
        .ok_or_else(|| MonarrError::Internal("expected medium R01 permit".into()))?;

    let barrier = Arc::new(Barrier::new(3));
    let t_release = tokio::spawn({
        let barrier = Arc::clone(&barrier);
        async move {
            barrier.wait().await;
            drop((held_heavy, held_medium));
            Ok(())
        }
    });
    let t_heavy = tokio::spawn({
        let admission = admission.clone();
        let barrier = Arc::clone(&barrier);
        async move {
            barrier.wait().await;
            let _p = admission.acquire_ffmpeg().await?;
            Ok(())
        }
    });
    let t_medium = tokio::spawn({
        let admission = admission.clone();
        let barrier = Arc::clone(&barrier);
        async move {
            barrier.wait().await;
            let _p = admission.acquire(AdmissionKind::TorrentVerify).await?;
            Ok(())
        }
    });

    await_task_with_timeout("reg_release", t_release).await?;
    await_task_with_timeout("reg_heavy", t_heavy).await?;
    await_task_with_timeout("reg_medium", t_medium).await?;

    let mut tail = [0u8; 6];
    handle.read_exact(&mut tail)?;
    assert_eq!(&tail, &payload[4..10]);
    drop(handle);

    assert_all_r01_permits_released(&admission);
    Ok(())
}

#[cfg(all(feature = "mediaserver", feature = "web"))]
struct R09MediaControlPlane;

#[cfg(all(feature = "mediaserver", feature = "web"))]
#[async_trait::async_trait]
impl monarr_kernel::ControlPlane for R09MediaControlPlane {
    async fn status_json(&self) -> Result<serde_json::Value> {
        Ok(serde_json::json!({ "ok": true }))
    }

    async fn list_modules(&self) -> Vec<monarr_core::ModuleDescriptor> {
        Vec::new()
    }

    async fn toggle_module(
        &self,
        id: monarr_core::ModuleId,
        _enabled: bool,
    ) -> Result<monarr_core::ModuleDescriptor> {
        Err(MonarrError::ModuleDisabled(id))
    }

    async fn require_module_enabled(&self, id: monarr_core::ModuleId) -> Result<()> {
        if id == monarr_core::ModuleId::MediaServer {
            Ok(())
        } else {
            Err(MonarrError::ModuleDisabled(id))
        }
    }

    async fn get_redacted_config(&self) -> Result<serde_json::Value> {
        Ok(serde_json::json!({}))
    }

    async fn patch_config(&self, _patch: serde_json::Value) -> Result<serde_json::Value> {
        Err(MonarrError::Policy("read-only test control plane".into()))
    }
}

#[cfg(all(feature = "mediaserver", feature = "web"))]
#[tokio::test]
async fn r09_mediaserver_shares_exclusive_db_and_cleans_up_before_reopen() -> Result<()> {
    let tmp = TempDirGuard::new("monarr-p04d-r09-shared-db");
    let root = tmp.0.canonicalize()?;
    let tv_root = root.join("tv");
    fs::create_dir_all(&tv_root)?;
    let media_path = tv_root.join("Night.Ferry.S01E01.mkv");
    let payload = b"0123456789abcdef";
    fs::write(&media_path, payload)?;
    let media_id = StorageEngine::inspect_file(&media_path)?;

    let db_path = root.join("shared.db");
    let db = Database::open(&db_path)?;
    let now = chrono::Utc::now();
    db.upsert_catalog_item(&CatalogItem {
        id: "item-r09".into(),
        kind: MediaKind::Tv,
        title: "Night Ferry".into(),
        year: Some(2024),
        external_id: None,
        monitored: true,
        quality_profile: "default".into(),
        root_path: tv_root.clone(),
        status: "available".into(),
        metadata_json: json!({}),
        created_at: now,
        updated_at: now,
    })
    .await?;
    let media_file_id = db
        .insert_media_file(&monarr_db::MediaFileEntry {
            id: "mf-r09".into(),
            catalog_item_id: "item-r09".into(),
            path: media_path,
            size_bytes: payload.len() as u64,
            dev: media_id.dev,
            ino: media_id.ino,
            quality_label: "1080p".into(),
            score: 0,
            source_info_hash: None,
            imported_at: now,
        })
        .await?;

    let mut cfg = test_monarr_config(&root);
    cfg.web.auth_bypass_local_lan = false;
    let key = "p04d-r09-reg-token";
    cfg.web.auth_token = Some(key.into());
    cfg.web.assistant_url = Some("http://127.0.0.1:9".into());

    let mediaserver = MediaServerEngine::new(cfg.mediaserver.clone(), db.clone())
        .with_user_token("p04d-r09-reg-user", key)
        .with_allowed_media_roots(vec![tv_root]);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let web = WebServerModule::new(
        WebAppState {
            cfg: cfg.web,
            control: Arc::new(R09MediaControlPlane),
            mcp: None,
            events: EventBus::new(16),
        },
        Some(mediaserver.router()),
    )
    .with_listener(Some(listener));
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let web_task = tokio::spawn(async move { monarr_core::Module::run(&web, token).await });

    let http = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| MonarrError::Internal(format!("build R09 reg http client: {e}")))?;
    let resp = http
        .get(format!("http://{addr}/media/Videos/{media_file_id}/stream"))
        .bearer_auth(key)
        .header("Range", "bytes=4-9")
        .send()
        .await
        .map_err(|e| MonarrError::Internal(format!("R09 reg range request: {e}")))?;
    assert_eq!(resp.status().as_u16(), 206);
    assert_eq!(
        resp.headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok()),
        Some(format!("bytes 4-9/{}", payload.len()).as_str())
    );
    let body = resp
        .bytes()
        .await
        .map_err(|e| MonarrError::Internal(format!("R09 reg body: {e}")))?;
    assert_eq!(body.as_ref(), &payload[4..=9]);

    drop(http);
    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), web_task)
        .await
        .map_err(|_| MonarrError::Internal("R09 reg web shutdown timed out".into()))?
        .map_err(|e| MonarrError::Internal(format!("R09 reg web panicked: {e}")))??;
    drop(db);

    let reopened = Database::open(&db_path)?;
    assert_eq!(reopened.list_media_files(None).await?.len(), 1);
    Ok(())
}
