//! W05 end-to-end admission overlap tests across real `AuthService` (Argon2id),
//! `CrossSeedEngine` (piece verification), and `TrashGuidesClient` (HTTP fetch).
//!
//! Real HLS, DVR recording, PAR2, and offline FFmpeg helper overlap checks remain
//! explicitly `pending` for `W14`/`W17` per Wave 1 coordinator directive `#46`.

use super::*;
use monarr_arr::ops::seerr::auth::{AuthService, CreateUserInput, UserRole};
use monarr_arr::policy::trash_client::TrashGuidesClient;
use monarr_core::config::{CrossSeedConfig, ExternalClientsConfig};
use monarr_core::ModuleId;
use monarr_kernel::{AdmissionKind, ContainerMemoryBudget, SharedAdmissionController, MIB};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

fn encode_bencode_bytes(raw: &[u8]) -> Vec<u8> {
    let mut out = format!("{}:", raw.len()).into_bytes();
    out.extend_from_slice(raw);
    out
}

fn make_single_file_v1_torrent(
    name: &str,
    payload: &[u8],
    piece_len: usize,
    announce: &str,
) -> Vec<u8> {
    let mut pieces = Vec::new();
    for chunk in payload.chunks(piece_len) {
        let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, chunk);
        pieces.extend_from_slice(digest.as_ref());
    }

    // Bencode dictionary keys must be lexicographically sorted:
    // info: length < name < piece length < pieces < private
    let mut info = Vec::from(b"d");
    info.extend_from_slice(&encode_bencode_bytes(b"length"));
    info.extend_from_slice(format!("i{}e", payload.len()).as_bytes());
    info.extend_from_slice(&encode_bencode_bytes(b"name"));
    info.extend_from_slice(&encode_bencode_bytes(name.as_bytes()));
    info.extend_from_slice(&encode_bencode_bytes(b"piece length"));
    info.extend_from_slice(format!("i{piece_len}e").as_bytes());
    info.extend_from_slice(&encode_bencode_bytes(b"pieces"));
    info.extend_from_slice(&encode_bencode_bytes(&pieces));
    info.extend_from_slice(&encode_bencode_bytes(b"private"));
    info.extend_from_slice(b"i1e");
    info.push(b'e');

    // root: announce < info
    let mut root = Vec::from(b"d");
    root.extend_from_slice(&encode_bencode_bytes(b"announce"));
    root.extend_from_slice(&encode_bencode_bytes(announce.as_bytes()));
    root.extend_from_slice(&encode_bencode_bytes(b"info"));
    root.extend_from_slice(&info);
    root.push(b'e');
    root
}

async fn spawn_trash_loopback_server() -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let active_c = Arc::clone(&active);
    let peak_c = Arc::clone(&peak);
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let active_c = Arc::clone(&active_c);
            let peak_c = Arc::clone(&peak_c);
            tokio::spawn(async move {
                let cur = active_c.fetch_add(1, Ordering::SeqCst) + 1;
                peak_c.fetch_max(cur, Ordering::SeqCst);

                let mut buf = [0u8; 2048];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let target = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");

                tokio::time::sleep(Duration::from_millis(20)).await;
                let body = if target.starts_with("/git/trees/") {
                    r#"{"sha":"w05tree","tree":[{"type":"blob","path":"metadata.json","sha":"m1","size":40},{"type":"blob","path":"docs/json/radarr/cf/alpha.json","sha":"a1","size":20},{"type":"blob","path":"docs/json/radarr/cf/beta.json","sha":"b1","size":20}]}"#.to_string()
                } else if target == "/metadata.json" {
                    r#"{"json_paths":{"radarr":{"custom_formats":["docs/json/radarr/cf"]},"sonarr":{}}}"#
                        .to_string()
                } else {
                    format!(r#"{{"path":"{target}"}}"#)
                };
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
                active_c.fetch_sub(1, Ordering::SeqCst);
            });
        }
    });
    (format!("http://{addr}"), peak, handle)
}

fn assert_admission_drained(adm: &SharedAdmissionController) {
    let snap = adm.snapshot();
    assert_eq!(snap.heavy_waiting, 0, "heavy_waiting leaked");
    assert_eq!(snap.medium_waiting, 0, "medium_waiting leaked");
    assert_eq!(
        snap.heavy_available, snap.heavy_capacity,
        "heavy_available leaked"
    );
    assert_eq!(
        snap.medium_available, snap.medium_capacity,
        "medium_available leaked"
    );
    assert_eq!(snap.argon2_kdf_available, 1, "argon2_kdf_available leaked");
    assert_eq!(
        snap.policy_sync_available, 1,
        "policy_sync_available leaked"
    );
    assert_eq!(
        snap.torrent_verify_available, snap.medium_capacity,
        "torrent_verify_available leaked"
    );
    assert_eq!(
        snap.reserved_memory_bytes, 0,
        "reserved_memory_bytes leaked"
    );
    assert_eq!(
        snap.reserved_scratch_bytes, 0,
        "reserved_scratch_bytes leaked"
    );
    assert_eq!(snap.active_children, 0, "active_children leaked");
}

#[tokio::test]
async fn w05_runtime_built_overlap_auth_crossseed_and_trash_client_share_single_admission() {
    let tmp = tempdir().expect("tempdir");
    let mut cfg = MonarrConfig::default();
    cfg.general.data_dir = tmp.path().to_path_buf();
    cfg.general.db_path = Some(tmp.path().join("monarr.db"));
    cfg.general.lock_runtime_mutations = false;
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.modules.set_enabled(ModuleId::Requests, true);
    cfg.modules.set_enabled(ModuleId::CrossSeed, true);
    cfg.modules.set_enabled(ModuleId::PolicySync, true);
    cfg.crossseed.verify_pieces_before_inject = true;
    cfg.crossseed.max_concurrent_verifications = 2;
    cfg.crossseed.link_dir = tmp.path().join("cross-seeds");
    cfg.crossseed.dry_run = true;

    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
    let snap0 = rt.admission.snapshot();

    // Seed real media files on disk for CrossSeedEngine piece verification.
    let dl_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&dl_dir).expect("create downloads dir");
    let payload_1 = vec![0x3Au8; 65_536];
    let payload_2 = vec![0x5Bu8; 49_152];
    std::fs::write(dl_dir.join("Runtime.W05.One.2025.mkv"), &payload_1).expect("write one");
    std::fs::write(dl_dir.join("Runtime.W05.Two.2025.mkv"), &payload_2).expect("write two");
    rt.storage
        .scan_root(&dl_dir, true)
        .await
        .expect("scan_root");

    let torrent_1 = make_single_file_v1_torrent(
        "Runtime.W05.One.2025.mkv",
        &payload_1,
        16_384,
        "http://127.0.0.1:9/announce",
    );
    let torrent_2 = make_single_file_v1_torrent(
        "Runtime.W05.Two.2025.mkv",
        &payload_2,
        16_384,
        "http://127.0.0.1:9/announce",
    );

    let (trash_url, trash_peak, trash_server) = spawn_trash_loopback_server().await;
    let trash_client = TrashGuidesClient::new(rt.http_pool.clone())
        .with_upstream_base_url(Some(trash_url))
        .with_admission(rt.admission.clone());

    // Pre-create one user via real Argon2idPasswordHasher on rt.auth_service,
    // then run concurrent Argon2id creation+login, cross-seed verification, and TRaSH HTTP sync
    // simultaneously through the single runtime `rt.admission`.
    rt.auth_service
        .create_user(CreateUserInput {
            username: "w05_rt_existing".into(),
            email: None,
            display_name: None,
            password: Some(SecretString::new("RuntimeOverlapPass!1")),
            role: UserRole::Viewer,
            permissions: None,
            movie_quota_limit: None,
            movie_quota_days: None,
            tv_quota_limit: None,
            tv_quota_days: None,
            auto_approve_movies: false,
            auto_approve_tv: false,
            auto_approve_4k: false,
            allow_4k_requests: false,
            enabled: true,
        })
        .await
        .expect("seed runtime user");

    let auth_create = {
        let auth = rt.auth_service.clone();
        tokio::spawn(async move {
            auth.create_user(CreateUserInput {
                username: "w05_rt_concurrent".into(),
                email: None,
                display_name: None,
                password: Some(SecretString::new("RuntimeOverlapPass!2")),
                role: UserRole::Viewer,
                permissions: None,
                movie_quota_limit: None,
                movie_quota_days: None,
                tv_quota_limit: None,
                tv_quota_days: None,
                auto_approve_movies: false,
                auto_approve_tv: false,
                auto_approve_4k: false,
                allow_4k_requests: false,
                enabled: true,
            })
            .await
        })
    };
    let auth_login = {
        let auth = rt.auth_service.clone();
        tokio::spawn(async move {
            auth.authenticate_local("w05_rt_existing", "RuntimeOverlapPass!1", None, None)
                .await
        })
    };
    let xseed_1 = {
        let cs = rt.crossseed.clone();
        tokio::spawn(async move { cs.try_match_and_inject(&torrent_1, true).await })
    };
    let xseed_2 = {
        let cs = rt.crossseed.clone();
        tokio::spawn(async move { cs.try_match_and_inject(&torrent_2, true).await })
    };
    let trash_sync = {
        let client = trash_client.clone();
        tokio::spawn(async move {
            let tree = client
                .fetch_tree("TRaSH-Guides/Guides", "master", None, None, true)
                .await?;
            let meta = client
                .fetch_metadata("TRaSH-Guides/Guides", &tree.tree_sha, None)
                .await?;
            let paths = vec![
                "docs/json/radarr/cf/alpha.json".to_string(),
                "docs/json/radarr/cf/beta.json".to_string(),
            ];
            let batch = client
                .fetch_json_batch("TRaSH-Guides/Guides", &tree.tree_sha, &paths, None)
                .await?;
            Ok::<_, MonarrError>((tree.tree_sha, meta, batch))
        })
    };

    let (res_create, res_login, res_x1, res_x2, res_trash) =
        tokio::try_join!(auth_create, auth_login, xseed_1, xseed_2, trash_sync)
            .expect("runtime overlap join");

    assert_eq!(
        res_create.expect("create_user").username,
        "w05_rt_concurrent"
    );
    let (verified_user, _sess) = res_login.expect("authenticate_local");
    assert_eq!(verified_user.username, "w05_rt_existing");
    assert!(res_x1.expect("xseed_1").piece_verified);
    assert!(res_x2.expect("xseed_2").piece_verified);
    let (tree_sha, trash_meta, trash_batch) = res_trash.expect("trash_sync");
    assert_eq!(tree_sha, "w05tree");
    assert_eq!(
        trash_meta.radarr.custom_formats,
        vec!["docs/json/radarr/cf"]
    );
    assert_eq!(trash_batch.len(), 2);
    assert!(trash_peak.load(Ordering::SeqCst) <= 4);

    trash_server.abort();

    let snap1 = rt.admission.snapshot();
    assert!(
        snap1.by_class["argon2_kdf"].granted - snap0.by_class["argon2_kdf"].granted >= 3,
        "expected runtime AuthService to use rt.admission for Argon2Kdf"
    );
    assert!(
        snap1.by_class["torrent_verify"].granted - snap0.by_class["torrent_verify"].granted >= 2,
        "expected runtime CrossSeedEngine to use rt.admission for TorrentVerify"
    );
    assert!(
        snap1.by_class["policy_sync"].granted - snap0.by_class["policy_sync"].granted >= 3,
        "expected TrashGuidesClient to use rt.admission for PolicySync"
    );
    assert_admission_drained(&rt.admission);
    rt.shutdown(Duration::from_secs(2)).await;
}

#[tokio::test]
async fn w05_constrained_256m_real_engines_overlap_pressure_and_recovery() {
    let tmp = tempdir().expect("tempdir");
    let db = Database::open_in_memory().expect("in-memory db");
    let storage = StorageEngine::new(db.clone());
    let events = EventBus::default();
    let router = TransferRouter::new(ExternalClientsConfig::default());
    let http_pool = HttpClientPool::new().expect("http pool");

    let budget = ContainerMemoryBudget::from_cgroup_limit(Some(256 * MIB));
    let adm = SharedAdmissionController::new(&budget);
    adm.set_simulated_rss_bytes(Some(16 * MIB));
    assert_eq!(adm.snapshot().medium_capacity, 1);

    let auth = AuthService::new(db.clone(), SecretVault::ephemeral()).with_admission(adm.clone());
    let xseed = CrossSeedEngine::new(
        CrossSeedConfig {
            link_dir: tmp.path().join("cross-seeds"),
            verify_pieces_before_inject: true,
            max_concurrent_verifications: 2,
            dry_run: true,
            ..Default::default()
        },
        db,
        storage.clone(),
        router,
        events,
    )
    .with_admission(adm.clone());

    let dl_dir = tmp.path().join("downloads");
    std::fs::create_dir_all(&dl_dir).expect("downloads dir");
    let payload = vec![0x7Cu8; 32_768];
    std::fs::write(dl_dir.join("Constrained.256m.2025.mkv"), &payload).expect("write media");
    storage.scan_root(&dl_dir, true).await.expect("scan_root");
    let torrent = make_single_file_v1_torrent(
        "Constrained.256m.2025.mkv",
        &payload,
        16_384,
        "http://127.0.0.1:9/announce",
    );

    let (trash_url, trash_peak, trash_server) = spawn_trash_loopback_server().await;
    let trash_client = TrashGuidesClient::new(http_pool)
        .with_upstream_base_url(Some(trash_url))
        .with_admission(adm.clone());

    // Hold the single 256m Medium slot via Background DbMaintenance so real Auth + Verify + Sync queue,
    // wait, and preempt any later background job when released.
    let bg_active = adm.acquire(AdmissionKind::DbMaintenance).await.expect("bg");
    let auth_job = {
        let auth = auth.clone();
        tokio::spawn(async move {
            auth.create_user(CreateUserInput {
                username: "w05_256m_user".into(),
                email: None,
                display_name: None,
                password: Some(SecretString::new("TightBudget!256m")),
                role: UserRole::Viewer,
                permissions: None,
                movie_quota_limit: None,
                movie_quota_days: None,
                tv_quota_limit: None,
                tv_quota_days: None,
                auto_approve_movies: false,
                auto_approve_tv: false,
                auto_approve_4k: false,
                allow_4k_requests: false,
                enabled: true,
            })
            .await?;
            auth.authenticate_local("w05_256m_user", "TightBudget!256m", None, None)
                .await
        })
    };
    let verify_job = {
        let cs = xseed.clone();
        tokio::spawn(async move { cs.try_match_and_inject(&torrent, true).await })
    };
    let sync_job = {
        let client = trash_client.clone();
        tokio::spawn(async move {
            client
                .fetch_json_batch(
                    "TRaSH-Guides/Guides",
                    "w05tree",
                    &[
                        "docs/json/radarr/cf/alpha.json".to_string(),
                        "docs/json/radarr/cf/beta.json".to_string(),
                    ],
                    None,
                )
                .await
        })
    };

    tokio::time::timeout(Duration::from_secs(1), async {
        while adm.snapshot().medium_waiting < 3 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("expected 3 real waiting jobs on 256m controller");
    drop(bg_active);

    let (auth_res, verify_res, sync_res) =
        tokio::try_join!(auth_job, verify_job, sync_job).expect("256m overlap join");
    assert_eq!(auth_res.expect("256m auth").0.username, "w05_256m_user");
    assert!(verify_res.expect("256m verify").piece_verified);
    assert_eq!(sync_res.expect("256m sync").len(), 2);
    assert!(trash_peak.load(Ordering::SeqCst) <= 2);

    // Verify Soft pressure sheds new background DbMaintenance while Interactive & Sync keep moving,
    // then clears back to Normal cleanly.
    adm.set_simulated_rss_bytes(Some(budget.soft_rss_bytes + 1024));
    assert!(matches!(
        adm.acquire(AdmissionKind::DbMaintenance).await,
        Err(MonarrError::RateLimited { .. })
    ));
    let (_u, _s) = auth
        .authenticate_local("w05_256m_user", "TightBudget!256m", None, None)
        .await
        .expect("interactive auth must survive Soft pressure");
    let meta = trash_client
        .fetch_metadata("TRaSH-Guides/Guides", "w05tree", None)
        .await
        .expect("tracker policy sync must survive Soft pressure");
    assert_eq!(meta.radarr.custom_formats, vec!["docs/json/radarr/cf"]);

    adm.set_simulated_rss_bytes(Some(16 * MIB));
    let recovered_bg = adm
        .acquire(AdmissionKind::DbMaintenance)
        .await
        .expect("background job recovers after pressure drops");
    drop(recovered_bg);

    trash_server.abort();

    let snap = adm.snapshot();
    assert!(snap.total_waits >= 3, "expected contended waits on 256m");
    assert!(snap.by_class["argon2_kdf"].granted >= 3);
    assert!(snap.by_class["torrent_verify"].granted >= 1);
    assert!(snap.by_class["policy_sync"].granted >= 2);
    assert!(snap.by_class["db_maintenance"].pressure_rejections >= 1);
    assert!(snap.by_class["db_maintenance"].recoveries >= 1);
    assert_admission_drained(&adm);
}
