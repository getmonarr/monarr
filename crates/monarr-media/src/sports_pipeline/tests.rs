use crate::sports_replay::ReplayGate;
use crate::{AddCatalogRequest, MediaManager};
use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use monarr_clients::TransferRouter;
use monarr_core::config::{ExternalClientsConfig, MediaConfig};
use monarr_core::sports::{
    EventScheduleWindow, IncomingSportsEvent, ProviderId, SportsCalendar, SportsEventRevision,
    SportsEventStatus,
};
use monarr_core::{
    AddTransferRequest, CatalogNode, CatalogNodeKind, DeletePolicy, EventBus, ImportMode,
    MediaKind, MonarrError, NodeStatus, ReleaseCandidate, Result, TransferAction, TransferBackend,
    TransferBackendKind, TransferFile, TransferFilePriority, TransferInfo, TransferState,
};
use monarr_db::rusqlite::TransactionBehavior;
use monarr_db::sports::{load_calendar_opt, save_calendar_tx};
use monarr_db::Database;
use monarr_indexers::IndexerHub;
use monarr_storage::StorageEngine;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tempfile::tempdir;

const INSTANCE_ID: &str = "mock-sports";
const FULL_TITLE: &str = "Premier.League.2026.05.01.City.vs.United.Full.Event.1080p.WEB-DL-GRP";
const FULL_HASH: &str = "0123456789abcdef0123456789abcdef01234567";
const HL_TITLE: &str = "Premier.League.2026.05.01.City.vs.United.Highlights.1080p.WEB-DL-GRP";
const HL_HASH: &str = "fedcba9876543210fedcba9876543210fedcba98";

struct SportsReplayBackend {
    sample_path: PathBuf,
    adds: AtomicUsize,
    transfers: Mutex<Vec<TransferInfo>>,
}

impl SportsReplayBackend {
    fn new(sample_path: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            sample_path,
            adds: AtomicUsize::new(0),
            transfers: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl TransferBackend for SportsReplayBackend {
    fn kind(&self) -> TransferBackendKind {
        TransferBackendKind::Qbittorrent
    }

    fn name(&self) -> &str {
        INSTANCE_ID
    }

    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        Ok(self.transfers.lock().unwrap().clone())
    }

    async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
        Ok(self
            .transfers
            .lock()
            .unwrap()
            .iter()
            .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
            .cloned())
    }

    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
        assert_eq!(
            self.adds.fetch_add(1, Ordering::SeqCst),
            0,
            "expected single submission"
        );
        let size = self.sample_path.metadata()?.len();
        let save_path = self.sample_path.parent().unwrap().to_path_buf();
        let info = TransferInfo {
            id: format!("tr-{FULL_HASH}"),
            info_hash: FULL_HASH.to_string(),
            name: FULL_TITLE.to_string(),
            backend: TransferBackendKind::Qbittorrent,
            instance_id: INSTANCE_ID.to_string(),
            state: TransferState::Seeding,
            is_private: true,
            category: req.category,
            tags: req.tags,
            save_path,
            content_path: Some(self.sample_path.clone()),
            total_bytes: size,
            downloaded_bytes: size,
            progress: 1.0,
            has_metadata: Some(true),
            amount_left: Some(0),
            added_at: Utc::now(),
            files: vec![TransferFile {
                index: 0,
                path: self.sample_path.clone(),
                size_bytes: size,
                verified_bytes: size,
                progress: 1.0,
                priority: TransferFilePriority::Normal,
                ..Default::default()
            }],
            ..Default::default()
        };
        self.transfers.lock().unwrap().push(info.clone());
        Ok(info)
    }

    async fn control_transfer(&self, _: &str, _: TransferAction, _: DeletePolicy) -> Result<()> {
        Ok(())
    }

    async fn health_check(&self) -> Result<()> {
        Ok(())
    }
}

async fn open_manager(
    db: Database,
    tv_root: PathBuf,
    backend: Arc<SportsReplayBackend>,
) -> Result<MediaManager> {
    let events = EventBus::default();
    let router = TransferRouter::new(ExternalClientsConfig::default());
    router.register_backend(backend).await;
    Ok(MediaManager::new(
        MediaConfig {
            tv_root,
            ..Default::default()
        },
        ImportMode::Hardlink,
        db.clone(),
        StorageEngine::new(db.clone()),
        IndexerHub::from_configs(&[], db, events.clone())?,
        router,
        events,
    ))
}

fn make_event_node(id: &str, item_id: &str, title: &str) -> CatalogNode {
    let now = Utc::now();
    CatalogNode {
        id: id.to_string(),
        catalog_item_id: item_id.to_string(),
        parent_node_id: None,
        node_kind: CatalogNodeKind::Event,
        index_number: None,
        secondary_index: None,
        title: title.to_string(),
        monitored: true,
        air_or_release_at: Some(now),
        status: NodeStatus::Wanted,
        cutoff_met: false,
        domain_meta: json!({}),
        created_at: now,
        updated_at: now,
    }
}

fn make_candidate(title: &str, info_hash: &str) -> ReleaseCandidate {
    ReleaseCandidate {
        id: format!("cand-{info_hash}"),
        indexer_id: "loopback".to_string(),
        indexer_name: "loopback".to_string(),
        title: title.to_string(),
        download_url: format!("magnet:?xt=urn:btih:{info_hash}"),
        info_hash: Some(info_hash.to_string()),
        size_bytes: 2_147_483_648,
        seeders: Some(15),
        leechers: Some(2),
        is_freeleech: false,
        download_volume_factor: 1.0,
        upload_volume_factor: 1.0,
        published_at: Some(Utc::now()),
        categories: Vec::new(),
        imdb_id: None,
        tmdb_id: None,
        tvdb_id: None,
        protocol: "torrent".to_string(),
        extra: BTreeMap::new(),
    }
}

fn make_incoming_event(
    provider_id: &ProviderId,
    item_id: &str,
    node_id: &str,
    title: &str,
    home: &str,
    away: &str,
    day: u32,
) -> IncomingSportsEvent {
    let start = Utc.with_ymd_and_hms(2026, 5, day, 19, 0, 0).unwrap();
    IncomingSportsEvent {
        canonical_id: provider_id.clone(),
        catalog_item_id: item_id.to_string(),
        catalog_node_id: node_id.to_string(),
        revision: SportsEventRevision {
            revision: 1,
            title: title.to_string(),
            competition: "Premier League".to_string(),
            home_competitor: Some(home.to_string()),
            away_competitor: Some(away.to_string()),
            doubleheader_game: None,
            schedule: EventScheduleWindow::new(start, 0, Some("UTC".to_string()), Some(120))
                .unwrap(),
            status: SportsEventStatus::Completed,
            postponed_to_utc: None,
            aliases: BTreeSet::new(),
            source_updated_at: start,
        },
        recording_refs: Vec::new(),
    }
}

fn ebml_element(id: &[u8], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(id.len() + 2 + body.len());
    out.extend_from_slice(id);
    if body.len() < 127 {
        out.push(0x80 | (body.len() as u8));
    } else {
        let len = body.len() as u16;
        out.extend_from_slice(&(0x4000u16 | len).to_be_bytes());
    }
    out.extend_from_slice(body);
    out
}

/// Build a minimal valid Matroska container with H.264 160x90 video + 48 kHz mono AAC tracks
/// so local unit tests run hermetically even when `ffmpeg` is absent from PATH.
fn minimal_matroska_sample() -> Vec<u8> {
    let ebml = ebml_element(
        &[0x1a, 0x45, 0xdf, 0xa3],
        &ebml_element(&[0x42, 0x82], b"matroska"),
    );

    let mut info_body = Vec::new();
    info_body.extend_from_slice(&ebml_element(
        &[0x2a, 0xd7, 0xb1],
        &1_000_000u32.to_be_bytes(),
    ));
    info_body.extend_from_slice(&ebml_element(&[0x44, 0x89], &1000.0f64.to_be_bytes()));
    let info = ebml_element(&[0x15, 0x49, 0xa9, 0x66], &info_body);

    let mut video_dims = Vec::new();
    video_dims.extend_from_slice(&ebml_element(&[0xb0], &160u16.to_be_bytes()));
    video_dims.extend_from_slice(&ebml_element(&[0xba], &90u16.to_be_bytes()));

    let mut video_track = Vec::new();
    video_track.extend_from_slice(&ebml_element(&[0x83], &[1]));
    video_track.extend_from_slice(&ebml_element(&[0x86], b"V_MPEG4/ISO/AVC"));
    video_track.extend_from_slice(&ebml_element(
        &[0x23, 0xe3, 0x83],
        &33_333_333u32.to_be_bytes(),
    ));
    video_track.extend_from_slice(&ebml_element(&[0xe0], &video_dims));

    let mut audio_cfg = Vec::new();
    audio_cfg.extend_from_slice(&ebml_element(&[0x9f], &[1]));
    audio_cfg.extend_from_slice(&ebml_element(&[0xb5], &48_000.0f32.to_be_bytes()));

    let mut audio_track = Vec::new();
    audio_track.extend_from_slice(&ebml_element(&[0x83], &[2]));
    audio_track.extend_from_slice(&ebml_element(&[0x86], b"A_AAC"));
    audio_track.extend_from_slice(&ebml_element(&[0xe1], &audio_cfg));

    let mut tracks_body = Vec::new();
    tracks_body.extend_from_slice(&ebml_element(&[0xae], &video_track));
    tracks_body.extend_from_slice(&ebml_element(&[0xae], &audio_track));
    let tracks = ebml_element(&[0x16, 0x54, 0xae, 0x6b], &tracks_body);

    let mut seg_body = Vec::new();
    seg_body.extend_from_slice(&info);
    seg_body.extend_from_slice(&tracks);
    let segment = ebml_element(&[0x18, 0x53, 0x80, 0x67], &seg_body);

    let mut file = Vec::with_capacity(ebml.len() + segment.len());
    file.extend_from_slice(&ebml);
    file.extend_from_slice(&segment);
    file
}

async fn generate_decodable_sample(path: &Path) -> Result<()> {
    match tokio::process::Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=10",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "1",
            "-c:v",
            "mpeg4",
            "-c:a",
            "aac",
            "-ac",
            "1",
        ])
        .arg(path)
        .status()
        .await
    {
        Ok(status) if status.success() => Ok(()),
        Ok(status) => Err(MonarrError::Internal(format!(
            "ffmpeg exited with status {status} generating sample {}",
            path.display()
        ))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            std::fs::write(path, minimal_matroska_sample())?;
            Ok(())
        }
        Err(err) => Err(err.into()),
    }
}

async fn committed_publication_receipt_count(db: &Database) -> Result<i64> {
    db.with_conn(|conn| {
        conn.query_row(
            "SELECT COUNT(*) FROM kv_settings
             WHERE key LIKE 'publication.import.v1.%'
               AND json_extract(value_json, '$.committed') = 1",
            [],
            |r| r.get(0),
        )
        .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await
}

#[tokio::test]
async fn sports_replay_pipeline_imports_verified_full_event_keeps_sibling_missing_and_skips_reopen_redelivery(
) -> Result<()> {
    let dir = tempdir()?;
    let db_path = dir.path().join("library.db");
    let tv_root = dir.path().join("tv");
    let dl_dir = dir.path().join("downloads");
    std::fs::create_dir_all(&tv_root)?;
    std::fs::create_dir_all(&dl_dir)?;

    let sample_path = dl_dir.join(format!("{FULL_TITLE}.mkv"));
    generate_decodable_sample(&sample_path).await?;

    let backend = SportsReplayBackend::new(sample_path.clone());
    let db = Database::open(&db_path)?;
    let mgr = open_manager(db.clone(), tv_root.clone(), backend.clone()).await?;

    let item = mgr
        .add_item(AddCatalogRequest {
            kind: MediaKind::Tv,
            title: "Premier League".into(),
            year: Some(2026),
            external_id: None,
            quality_profile: Some("HD-1080p".into()),
            monitored: true,
            root_path: Some(tv_root.join("Premier League")),
        })
        .await?;

    let ev1_node = make_event_node("ev-1", &item.id, "City vs United");
    let ev2_node = make_event_node("ev-2", &item.id, "Arsenal vs Chelsea");
    mgr.add_node(ev1_node.clone()).await?;
    mgr.add_node(ev2_node.clone()).await?;

    let ev1_id = ProviderId::new("sportradar", "ev-1")?;
    let ev2_id = ProviderId::new("sportradar", "ev-2")?;
    let mut cal = SportsCalendar::new();
    let p1 = cal.plan_apply(
        &make_incoming_event(
            &ev1_id,
            &item.id,
            "ev-1",
            "City vs United",
            "City",
            "United",
            1,
        ),
        Utc::now(),
    )?;
    cal.apply_planned(p1)?;
    let p2 = cal.plan_apply(
        &make_incoming_event(
            &ev2_id,
            &item.id,
            "ev-2",
            "Arsenal vs Chelsea",
            "Arsenal",
            "Chelsea",
            2,
        ),
        Utc::now(),
    )?;
    cal.apply_planned(p2)?;
    db.with_conn(move |conn| {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| MonarrError::Database(e.to_string()))?;
        save_calendar_tx(&tx, &cal)?;
        tx.commit()
            .map_err(|e| MonarrError::Database(e.to_string()))
    })
    .await?;

    // Highlights must be rejected and leave the event unfulfilled with zero imports.
    let hl_cand = make_candidate(HL_TITLE, HL_HASH);
    assert!(mgr
        .review_manual_grab(&item.id, &hl_cand, None, vec!["ev-1".into()], false)
        .await
        .is_err());
    let cal_after_hl = db.with_conn(|conn| load_calendar_opt(conn)).await?.unwrap();
    assert!(!cal_after_hl.get(&ev1_id).unwrap().is_fulfilled());
    assert!(db.list_media_files(Some(item.id.clone())).await?.is_empty());
    assert_eq!(
        mgr.list_nodes(&item.id)
            .await?
            .into_iter()
            .find(|n| n.id == "ev-1")
            .unwrap()
            .status,
        NodeStatus::Wanted
    );

    // Approve full-event replay (force forbidden) and submit to mock backend.
    let full_cand = make_candidate(FULL_TITLE, FULL_HASH);
    assert!(mgr
        .review_manual_grab(&item.id, &full_cand, None, vec!["ev-1".into()], true)
        .await
        .is_err());
    let (target_nodes, explanation) = mgr
        .review_manual_grab(&item.id, &full_cand, None, vec!["ev-1".into()], false)
        .await?;
    assert_eq!(target_nodes, vec!["ev-1".to_string()]);
    assert!(explanation.accepted);

    let binding = mgr
        .grab_candidate_on_instance(
            &item.id,
            target_nodes,
            &full_cand,
            &explanation,
            Some("tv".into()),
            Some(INSTANCE_ID),
        )
        .await?;
    assert_eq!(backend.adds.load(Ordering::SeqCst), 1);

    let stored_binding = db
        .find_transfer_bindings_by_hash(&binding.info_hash)
        .await?
        .into_iter()
        .find(|b| b.id == binding.id)
        .expect("persisted binding");
    let gate: ReplayGate =
        serde_json::from_value(stored_binding.grab_explanation["sports_replay_v1"].clone())
            .map_err(|e| MonarrError::Parse(e.to_string()))?;
    assert_eq!(
        gate,
        ReplayGate {
            event_id: ev1_id.clone(),
            revision: 1,
            node_id: "ev-1".to_string()
        }
    );

    let attempt = db
        .torrent_attempts_for_hash(&binding.info_hash)
        .await?
        .into_iter()
        .find(|a| a.job_id == binding.id)
        .expect("active attempt")
        .reference()?;
    let imported = mgr.complete_transfer_attempt(&attempt).await?;
    assert_eq!(imported.len(), 1);

    // Verify accepted calendar coverage, exact node + one file, one receipt, and unfulfilled sibling.
    let cal_after_import = db.with_conn(|conn| load_calendar_opt(conn)).await?.unwrap();
    assert!(cal_after_import.get(&ev1_id).unwrap().is_fulfilled());
    assert!(!cal_after_import.get(&ev2_id).unwrap().is_fulfilled());

    let files = db.list_media_files(Some(item.id.clone())).await?;
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].id, imported[0].media_file_id);
    let details = db.list_media_file_details_for_item(&item.id).await?;
    assert_eq!(details.len(), 1);
    assert_eq!(details[0].media_file_id, files[0].id);
    assert_eq!(details[0].node_ids, vec!["ev-1".to_string()]);

    let nodes = mgr.list_nodes(&item.id).await?;
    assert_eq!(
        nodes.iter().find(|n| n.id == "ev-1").unwrap().status,
        NodeStatus::Available
    );
    assert_eq!(
        nodes.iter().find(|n| n.id == "ev-2").unwrap().status,
        NodeStatus::Wanted
    );
    assert_eq!(committed_publication_receipt_count(&db).await?, 1);
    assert_eq!(db.list_grab_history_for_item(&item.id).await?.len(), 1);
    let effects_before = db.due_import_effects().await?;

    // Reopen DB and redeliver via both entrypoints; prove zero extra submissions or effects.
    drop(mgr);
    drop(db);
    let db2 = Database::open(&db_path)?;
    let mgr2 = open_manager(db2.clone(), tv_root, backend.clone()).await?;
    assert!(mgr2.complete_transfer_attempt(&attempt).await?.is_empty());
    assert!(mgr2
        .process_completed_transfer(&binding.info_hash, &dl_dir)
        .await?
        .is_empty());

    assert_eq!(backend.adds.load(Ordering::SeqCst), 1);
    assert_eq!(db2.list_media_files(Some(item.id.clone())).await?.len(), 1);
    assert_eq!(db2.list_grab_history_for_item(&item.id).await?.len(), 1);
    assert_eq!(committed_publication_receipt_count(&db2).await?, 1);
    assert_eq!(db2.due_import_effects().await?, effects_before);
    let cal_reopened = db2
        .with_conn(|conn| load_calendar_opt(conn))
        .await?
        .unwrap();
    assert!(cal_reopened.get(&ev1_id).unwrap().is_fulfilled());
    assert!(!cal_reopened.get(&ev2_id).unwrap().is_fulfilled());
    Ok(())
}
