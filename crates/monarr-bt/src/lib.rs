pub mod bencode;
pub mod metainfo;
pub mod policy;
pub mod tracker;
pub mod wire;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use metainfo::TorrentMetainfo;
use monarr_core::config::BtNativeConfig;
use monarr_core::{
    AddTransferRequest, DeletePolicy, EventBus, Module, ModuleId, MonarrError, MonarrEvent, Result,
    TransferAction, TransferBackend, TransferBackendKind, TransferFile, TransferInfo,
    TransferSource, TransferState,
};
use monarr_db::Database;
use monarr_storage::StorageEngine;
use policy::{generate_honest_peer_id, SwarmPolicy};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use tracker::{announce, AnnounceEvent, AnnounceParams};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedTorrent {
    metainfo: TorrentMetainfo,
    policy: SwarmPolicy,
    save_path: PathBuf,
    category: Option<String>,
    tags: Vec<String>,
    state: TransferState,
    downloaded_bytes: u64,
    uploaded_bytes: u64,
    seed_time_secs: u64,
    tracker_status: Option<String>,
    added_at: DateTime<Utc>,
    completed_at: Option<DateTime<Utc>>,
}

#[derive(Clone)]
pub struct NativeBtEngine {
    cfg: BtNativeConfig,
    peer_id: [u8; 20],
    http: Client,
    db: Database,
    storage: StorageEngine,
    events: EventBus,
    torrents: Arc<RwLock<BTreeMap<String, PersistedTorrent>>>,
}

impl NativeBtEngine {
    pub fn new(
        cfg: BtNativeConfig,
        db: Database,
        storage: StorageEngine,
        events: EventBus,
    ) -> Result<Self> {
        let peer_id = generate_honest_peer_id(&cfg.peer_id_prefix)?;
        let http = Client::builder()
            .user_agent(cfg.user_agent.clone())
            .timeout(Duration::from_secs(cfg.announce_timeout_secs.max(3)))
            .build()
            .map_err(|e| MonarrError::Network(e.to_string()))?;

        let engine = Self {
            cfg,
            peer_id,
            http,
            db,
            storage,
            events,
            torrents: Arc::new(RwLock::new(BTreeMap::new())),
        };
        engine.load_resume_state_sync()?;
        Ok(engine)
    }

    pub fn peer_id(&self) -> [u8; 20] {
        self.peer_id
    }

    fn listen_port(&self) -> u16 {
        self.cfg
            .listen_addr
            .rsplit(':')
            .next()
            .and_then(|p| p.parse().ok())
            .unwrap_or(6881)
    }

    fn resume_file_path(&self) -> PathBuf {
        self.cfg.resume_dir.join("resume_state.json")
    }

    fn load_resume_state_sync(&self) -> Result<()> {
        let path = self.resume_file_path();
        if !path.exists() {
            return Ok(());
        }
        let raw = std::fs::read_to_string(&path)?;
        let loaded: BTreeMap<String, PersistedTorrent> = serde_json::from_str(&raw)
            .map_err(|e| MonarrError::Parse(format!("corrupt bt resume state: {e}")))?;
        if let Ok(mut guard) = self.torrents.try_write() {
            *guard = loaded;
        }
        Ok(())
    }

    async fn save_resume_state(&self) -> Result<()> {
        std::fs::create_dir_all(&self.cfg.resume_dir)?;
        let snapshot = self.torrents.read().await.clone();
        let data = serde_json::to_vec_pretty(&snapshot)
            .map_err(|e| MonarrError::Internal(e.to_string()))?;
        let target = self.resume_file_path();
        let tmp = target.with_extension("json.tmp");
        std::fs::write(&tmp, data)?;
        std::fs::rename(&tmp, &target)?;
        Ok(())
    }

    fn to_transfer_info(pt: &PersistedTorrent) -> TransferInfo {
        let total = pt.metainfo.total_size;
        let progress = if total == 0 {
            0.0
        } else {
            (pt.downloaded_bytes as f64 / total as f64).clamp(0.0, 1.0)
        };
        let ratio = if pt.downloaded_bytes == 0 {
            if pt.uploaded_bytes > 0 {
                1.0
            } else {
                0.0
            }
        } else {
            pt.uploaded_bytes as f64 / pt.downloaded_bytes as f64
        };
        let files = pt
            .metainfo
            .resolved_file_paths(&pt.save_path)
            .into_iter()
            .map(|(path, size_bytes)| TransferFile {
                path,
                size_bytes,
                progress,
            })
            .collect();

        TransferInfo {
            id: pt.metainfo.info_hash_v1_hex.clone(),
            info_hash: pt.metainfo.info_hash_v1_hex.clone(),
            name: pt.metainfo.name.clone(),
            backend: TransferBackendKind::NativeBt,
            state: pt.state,
            is_private: pt.metainfo.is_private,
            tracker_domain: pt.metainfo.tracker_domain(),
            tracker_status: pt.tracker_status.clone(),
            category: pt.category.clone(),
            tags: pt.tags.clone(),
            save_path: pt.save_path.clone(),
            total_bytes: total,
            downloaded_bytes: pt.downloaded_bytes,
            uploaded_bytes: pt.uploaded_bytes,
            download_rate_bps: 0,
            upload_rate_bps: 0,
            progress,
            ratio,
            seed_time_secs: pt.seed_time_secs,
            added_at: pt.added_at,
            completed_at: pt.completed_at,
            files,
        }
    }

    pub async fn swarm_policy(&self, info_hash: &str) -> Option<SwarmPolicy> {
        self.torrents
            .read()
            .await
            .get(&info_hash.to_ascii_lowercase())
            .map(|t| t.policy)
    }

    async fn announce_one(
        &self,
        pt: &PersistedTorrent,
        event: AnnounceEvent,
        timeout: Duration,
    ) -> Option<String> {
        let url = pt.metainfo.all_announce_urls().into_iter().next()?;
        let left = pt.metainfo.total_size.saturating_sub(pt.downloaded_bytes);
        let params = AnnounceParams {
            announce_url: url,
            info_hash: pt.metainfo.info_hash_v1,
            peer_id: self.peer_id,
            port: self.listen_port(),
            uploaded: pt.uploaded_bytes,
            downloaded: pt.downloaded_bytes,
            left,
            event,
            numwant: if event == AnnounceEvent::Stopped {
                0
            } else {
                50
            },
        };
        match announce(&self.http, &params, timeout).await {
            Ok(resp) => Some(format!(
                "ok (peers={}, seeders={}, interval={}s)",
                resp.peers.len(),
                resp.complete.unwrap_or(0),
                resp.interval
            )),
            Err(e) => Some(format!("error: {e}")),
        }
    }

    /// Gracefully flush `event=stopped` announces to trackers for all active torrents on shutdown.
    pub async fn flush_stopped_announces(&self) {
        let timeout = Duration::from_secs(self.cfg.shutdown_announce_timeout_secs.max(1));
        let active: Vec<PersistedTorrent> = {
            let guard = self.torrents.read().await;
            guard
                .values()
                .filter(|t| {
                    matches!(
                        t.state,
                        TransferState::Downloading | TransferState::Seeding | TransferState::Queued
                    )
                })
                .cloned()
                .collect()
        };
        for pt in active {
            let status = self
                .announce_one(&pt, AnnounceEvent::Stopped, timeout)
                .await;
            info!(
                info_hash = %pt.metainfo.info_hash_v1_hex,
                status = ?status,
                "flushed shutdown stopped announce"
            );
        }
        if let Err(e) = self.save_resume_state().await {
            warn!(error = %e, "failed to save bt resume state on shutdown");
        }
    }

    fn verify_existing_data(meta: &TorrentMetainfo, save_path: &Path) -> bool {
        let paths: Vec<PathBuf> = meta
            .resolved_file_paths(save_path)
            .into_iter()
            .map(|(p, _)| p)
            .collect();
        if !paths.iter().all(|p| p.exists()) {
            return false;
        }
        match meta.verify_pieces_against_paths(&paths) {
            Ok((verified, total)) => total > 0 && verified == total,
            Err(_) => false,
        }
    }
}

#[async_trait]
impl TransferBackend for NativeBtEngine {
    fn kind(&self) -> TransferBackendKind {
        TransferBackendKind::NativeBt
    }

    fn name(&self) -> &str {
        "native_bt"
    }

    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        let guard = self.torrents.read().await;
        Ok(guard.values().map(Self::to_transfer_info).collect())
    }

    async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
        let guard = self.torrents.read().await;
        Ok(guard
            .get(&info_hash.to_ascii_lowercase())
            .map(Self::to_transfer_info))
    }

    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
        let meta = match req.source {
            TransferSource::TorrentBytes(raw) => TorrentMetainfo::from_bytes(&raw)?,
            TransferSource::Magnet(uri) => parse_magnet_stub(&uri)?,
            TransferSource::NzbBytes(_) => {
                return Err(MonarrError::Transfer {
                    backend: "native_bt".into(),
                    message: "NZB source cannot be added to native BitTorrent backend".into(),
                });
            }
        };

        let policy = SwarmPolicy::derive(&meta, &self.cfg);
        let save_path = req
            .save_path
            .unwrap_or_else(|| self.cfg.download_dir.clone());
        std::fs::create_dir_all(&save_path)?;

        let pre_verified = if req.skip_hash_check {
            meta.resolved_file_paths(&save_path)
                .iter()
                .all(|(p, _)| p.exists())
        } else {
            Self::verify_existing_data(&meta, &save_path)
        };

        let state = if req.paused {
            TransferState::Paused
        } else if pre_verified {
            TransferState::Seeding
        } else {
            TransferState::Downloading
        };

        let downloaded_bytes = if pre_verified { meta.total_size } else { 0 };
        let completed_at = if pre_verified { Some(Utc::now()) } else { None };
        let hash = meta.info_hash_v1_hex.clone();

        let mut pt = PersistedTorrent {
            metainfo: meta,
            policy,
            save_path,
            category: req.category,
            tags: req.tags,
            state,
            downloaded_bytes,
            uploaded_bytes: 0,
            seed_time_secs: 0,
            tracker_status: None,
            added_at: Utc::now(),
            completed_at,
        };

        if !req.paused {
            let status = self
                .announce_one(
                    &pt,
                    AnnounceEvent::Started,
                    Duration::from_secs(self.cfg.announce_timeout_secs.max(3)),
                )
                .await;
            pt.tracker_status = status;
        }

        let info = Self::to_transfer_info(&pt);
        {
            let mut guard = self.torrents.write().await;
            guard.insert(hash.clone(), pt);
        }
        self.save_resume_state().await?;
        let _ = self.db.upsert_transfer(&info).await;
        self.events.publish(MonarrEvent::TransferAdded {
            info_hash: hash,
            name: info.name.clone(),
            backend: TransferBackendKind::NativeBt,
            at: Utc::now(),
        });
        Ok(info)
    }

    async fn control_transfer(
        &self,
        info_hash: &str,
        action: TransferAction,
        delete_policy: DeletePolicy,
    ) -> Result<()> {
        let key = info_hash.to_ascii_lowercase();
        match action {
            TransferAction::Pause => {
                let pt_opt = {
                    let mut guard = self.torrents.write().await;
                    if let Some(t) = guard.get_mut(&key) {
                        t.state = TransferState::Paused;
                        Some(t.clone())
                    } else {
                        None
                    }
                };
                if let Some(pt) = pt_opt {
                    let _ = self
                        .announce_one(&pt, AnnounceEvent::Stopped, Duration::from_secs(5))
                        .await;
                    self.save_resume_state().await?;
                    let _ = self.db.upsert_transfer(&Self::to_transfer_info(&pt)).await;
                } else {
                    return Err(MonarrError::NotFound(format!(
                        "torrent '{info_hash}' not found"
                    )));
                }
            }
            TransferAction::Resume => {
                let pt_opt = {
                    let mut guard = self.torrents.write().await;
                    if let Some(t) = guard.get_mut(&key) {
                        t.state = if t.downloaded_bytes >= t.metainfo.total_size
                            && t.metainfo.total_size > 0
                        {
                            TransferState::Seeding
                        } else {
                            TransferState::Downloading
                        };
                        Some(t.clone())
                    } else {
                        None
                    }
                };
                if let Some(pt) = pt_opt {
                    let status = self
                        .announce_one(&pt, AnnounceEvent::Started, Duration::from_secs(5))
                        .await;
                    if let Some(t) = self.torrents.write().await.get_mut(&key) {
                        t.tracker_status = status;
                    }
                    self.save_resume_state().await?;
                } else {
                    return Err(MonarrError::NotFound(format!(
                        "torrent '{info_hash}' not found"
                    )));
                }
            }
            TransferAction::Recheck => {
                let mut guard = self.torrents.write().await;
                let t = guard.get_mut(&key).ok_or_else(|| {
                    MonarrError::NotFound(format!("torrent '{info_hash}' not found"))
                })?;
                if Self::verify_existing_data(&t.metainfo, &t.save_path) {
                    t.downloaded_bytes = t.metainfo.total_size;
                    t.state = TransferState::Seeding;
                    t.completed_at = Some(Utc::now());
                } else {
                    t.downloaded_bytes = 0;
                    t.state = TransferState::Downloading;
                }
                let info = Self::to_transfer_info(t);
                drop(guard);
                self.save_resume_state().await?;
                let _ = self.db.upsert_transfer(&info).await;
            }
            TransferAction::Remove => {
                let removed = {
                    let mut guard = self.torrents.write().await;
                    guard.remove(&key)
                }
                .ok_or_else(|| MonarrError::NotFound(format!("torrent '{info_hash}' not found")))?;

                let _ = self
                    .announce_one(&removed, AnnounceEvent::Stopped, Duration::from_secs(5))
                    .await;

                if delete_policy != DeletePolicy::TorrentOnly {
                    for (path, _) in removed.metainfo.resolved_file_paths(&removed.save_path) {
                        let _ = self
                            .storage
                            .delete_with_policy(&path, delete_policy, false)
                            .await;
                    }
                }
                self.save_resume_state().await?;
            }
        }
        Ok(())
    }

    async fn health_check(&self) -> Result<()> {
        Ok(())
    }
}

#[async_trait]
impl Module for NativeBtEngine {
    fn id(&self) -> ModuleId {
        ModuleId::BtNative
    }

    fn display_name(&self) -> &'static str {
        "Native BitTorrent Engine"
    }

    fn description(&self) -> &'static str {
        "Pure-Rust BitTorrent engine with BEP-27 private-flag isolation, HTTP/UDP announces, and crash-safe resume state"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        let mut ticker = tokio::time::interval(Duration::from_secs(60));
        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    self.flush_stopped_announces().await;
                    break;
                }
                _ = ticker.tick() => {
                    let mut guard = self.torrents.write().await;
                    for pt in guard.values_mut() {
                        if pt.state == TransferState::Seeding {
                            pt.seed_time_secs = pt.seed_time_secs.saturating_add(60);
                        }
                    }
                    drop(guard);
                    let _ = self.save_resume_state().await;
                }
            }
        }
        Ok(())
    }
}

fn parse_magnet_stub(uri: &str) -> Result<TorrentMetainfo> {
    let parsed =
        url::Url::parse(uri).map_err(|e| MonarrError::Parse(format!("invalid magnet URI: {e}")))?;
    if parsed.scheme() != "magnet" {
        return Err(MonarrError::Parse("URI is not a magnet link".into()));
    }
    let mut info_hash_hex = None;
    let mut name = None;
    let mut trackers = Vec::new();
    for (k, v) in parsed.query_pairs() {
        match k.as_ref() {
            "xt" => {
                if let Some(h) = v.strip_prefix("urn:btih:") {
                    info_hash_hex = Some(h.to_ascii_lowercase());
                }
            }
            "dn" => name = Some(v.into_owned()),
            "tr" => trackers.push(v.into_owned()),
            _ => {}
        }
    }
    let hex_hash = info_hash_hex
        .ok_or_else(|| MonarrError::Parse("magnet URI missing xt=urn:btih:...".into()))?;
    let bytes = hex::decode(&hex_hash)
        .map_err(|_| MonarrError::Parse("magnet btih must be 40-char hex".into()))?;
    if bytes.len() != 20 {
        return Err(MonarrError::Parse("magnet btih must be 20 bytes".into()));
    }
    let mut info_hash_v1 = [0u8; 20];
    info_hash_v1.copy_from_slice(&bytes);
    Ok(TorrentMetainfo {
        info_hash_v1,
        info_hash_v1_hex: hex_hash.clone(),
        info_hash_v2_hex: None,
        name: name.unwrap_or(hex_hash),
        piece_length: 262_144,
        pieces_v1: Vec::new(),
        files: Vec::new(),
        total_size: 0,
        is_single_file: true,
        is_private: false,
        announce: trackers.first().cloned(),
        announce_list: if trackers.is_empty() {
            Vec::new()
        } else {
            vec![trackers]
        },
        source: None,
        comment: None,
        created_by: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bencode::BencodeValue;
    use crate::wire::{fetch_verified_piece, Handshake, PeerMessage};
    use axum::{extract::Query, routing::get, Router};
    use sha1::{Digest, Sha1};
    use std::collections::HashMap;
    use std::sync::Mutex;
    use tempfile::tempdir;
    use tokio::io::AsyncWriteExt;
    use tokio::net::TcpListener;

    fn build_test_torrent(announce: &str, name: &str, data: &[u8], private: bool) -> Vec<u8> {
        let piece_hash = Sha1::digest(data);
        let mut info = BTreeMap::new();
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(name.as_bytes().to_vec()),
        );
        info.insert(b"length".to_vec(), BencodeValue::Int(data.len() as i64));
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16384));
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(piece_hash.to_vec()));
        if private {
            info.insert(b"private".to_vec(), BencodeValue::Int(1));
        }
        let mut root = BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(announce.as_bytes().to_vec()),
        );
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        BencodeValue::Dict(root).encode()
    }

    #[tokio::test]
    async fn private_torrent_flushes_started_and_stopped_announces_on_shutdown() {
        let seen_events = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_clone = Arc::clone(&seen_events);

        let app = Router::new().route(
            "/announce",
            get(move |Query(q): Query<HashMap<String, String>>| {
                let seen = Arc::clone(&seen_clone);
                async move {
                    if let Some(ev) = q.get("event") {
                        seen.lock().unwrap().push(ev.clone());
                    }
                    let mut resp = BTreeMap::new();
                    resp.insert(b"interval".to_vec(), BencodeValue::Int(1800));
                    resp.insert(b"complete".to_vec(), BencodeValue::Int(5));
                    resp.insert(b"peers".to_vec(), BencodeValue::Bytes(Vec::new()));
                    BencodeValue::Dict(resp).encode()
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempdir().unwrap();
        let dl_dir = dir.path().join("dl");
        std::fs::create_dir_all(&dl_dir).unwrap();
        let payload = b"hello monarr private tracker payload";
        std::fs::write(dl_dir.join("movie.mkv"), payload).unwrap();

        let torrent_bytes = build_test_torrent(
            &format!("http://{addr}/announce"),
            "movie.mkv",
            payload,
            true,
        );

        let db = Database::open_in_memory().unwrap();
        let storage = StorageEngine::new(db.clone());
        let cfg = BtNativeConfig {
            download_dir: dl_dir.clone(),
            resume_dir: dir.path().join("resume"),
            ..Default::default()
        };
        let engine = NativeBtEngine::new(cfg, db, storage, EventBus::default()).unwrap();

        let added = engine
            .add_transfer(AddTransferRequest {
                source: TransferSource::TorrentBytes(torrent_bytes),
                save_path: Some(dl_dir),
                category: Some("movies".into()),
                tags: vec![],
                paused: false,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
            })
            .await
            .unwrap();

        assert!(added.is_private);
        assert_eq!(added.state, TransferState::Seeding);
        let policy = engine.swarm_policy(&added.info_hash).await.unwrap();
        assert!(!policy.dht_enabled && !policy.pex_enabled && !policy.lsd_enabled);

        engine.flush_stopped_announces().await;
        let events = seen_events.lock().unwrap().clone();
        assert!(events.contains(&"started".to_string()));
        assert!(events.contains(&"stopped".to_string()));
    }

    #[tokio::test]
    async fn loopback_peer_wire_exchanges_and_verifies_piece_sha1() {
        let payload = vec![0xABu8; 24_000];
        let mut expected_sha1 = [0u8; 20];
        expected_sha1.copy_from_slice(&Sha1::digest(&payload));
        let info_hash = [0x11u8; 20];
        let seeder_id = generate_honest_peer_id("-MN0100-").unwrap();
        let leecher_id = generate_honest_peer_id("-MN0100-").unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seed_data = payload.clone();

        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let hs = Handshake::read_from(&mut sock).await.unwrap();
            assert_eq!(hs.info_hash, info_hash);
            // Private torrent must not advertise BEP-10 extension bit.
            assert_eq!(hs.reserved[5] & 0x10, 0);
            sock.write_all(&Handshake::new(info_hash, seeder_id, false).encode())
                .await
                .unwrap();
            let msg = PeerMessage::read_from(&mut sock).await.unwrap();
            assert_eq!(msg, PeerMessage::Interested);
            PeerMessage::Unchoke.write_to(&mut sock).await.unwrap();

            while let Ok(PeerMessage::Request {
                index,
                begin,
                length,
            }) = PeerMessage::read_from(&mut sock).await
            {
                let start = begin as usize;
                let end = start + length as usize;
                PeerMessage::Piece {
                    index,
                    begin,
                    block: seed_data[start..end].to_vec(),
                }
                .write_to(&mut sock)
                .await
                .unwrap();
            }
        });

        let mut client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let fetched = fetch_verified_piece(
            &mut client,
            info_hash,
            leecher_id,
            0,
            payload.len(),
            &expected_sha1,
            true,
        )
        .await
        .unwrap();
        assert_eq!(fetched, payload);
    }
}
