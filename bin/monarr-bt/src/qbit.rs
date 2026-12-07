use crate::control::{check_tracker_and_daemon_url_policy, StandaloneBtControlPlane};
use async_trait::async_trait;
use axum::http::{header, HeaderMap, StatusCode};
use monarr_core::{
    AddTransferRequest, DeletePolicy, MonarrError, Result, SecretString, TransferAction,
    TransferInfo,
};
use monarr_kernel::ControlPlane;
use monarr_qbit_compat::{
    constant_time_secret_eq, QbitBtPrefsPatch, QbitCategoryDto, QbitCompatBackend,
    QbitCompatBridge, QbitCompatConfig, QbitQueueOp, QbitRuntimeSettings,
};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{watch, Mutex};

const TRANSFERS_CACHE_TTL: Duration = Duration::from_secs(2);

/// Bounded 2-second single-flight cache over `ControlPlane::list_transfers` so concurrent
/// qBittorrent pollers (`sync/maindata`, `torrents/info`) coalesce cleanly without unbounded growth.
struct SingleFlightTransfersCache {
    ttl: Duration,
    snapshot_tx: watch::Sender<Option<(Instant, Arc<Vec<TransferInfo>>)>>,
    _snapshot_rx: watch::Receiver<Option<(Instant, Arc<Vec<TransferInfo>>)>>,
    refresh_lock: Mutex<()>,
}

impl SingleFlightTransfersCache {
    fn new(ttl: Duration) -> Self {
        let (snapshot_tx, snapshot_rx) = watch::channel(None);
        Self {
            ttl,
            snapshot_tx,
            _snapshot_rx: snapshot_rx,
            refresh_lock: Mutex::new(()),
        }
    }

    fn fresh_snapshot(&self) -> Option<Arc<Vec<TransferInfo>>> {
        let guard = self.snapshot_tx.borrow();
        guard
            .as_ref()
            .filter(|(at, _)| at.elapsed() < self.ttl)
            .map(|(_, items)| Arc::clone(items))
    }

    async fn get(&self, control: &StandaloneBtControlPlane) -> Result<Arc<Vec<TransferInfo>>> {
        if let Some(hit) = self.fresh_snapshot() {
            return Ok(hit);
        }
        let _refresh = self.refresh_lock.lock().await;
        if let Some(hit) = self.fresh_snapshot() {
            return Ok(hit);
        }
        let fresh = Arc::new(control.list_transfers().await?);
        let _ = self
            .snapshot_tx
            .send(Some((Instant::now(), Arc::clone(&fresh))));
        Ok(fresh)
    }

    async fn invalidate(&self) {
        let _refresh = self.refresh_lock.lock().await;
        let _ = self.snapshot_tx.send(None);
    }
}

/// Standalone `QbitCompatBackend` backed by `StandaloneBtControlPlane`.
pub struct StandaloneQbitBackend {
    control: Arc<StandaloneBtControlPlane>,
    transfers_cache: SingleFlightTransfersCache,
}

impl StandaloneQbitBackend {
    pub fn new(control: Arc<StandaloneBtControlPlane>) -> Self {
        Self {
            control,
            transfers_cache: SingleFlightTransfersCache::new(TRANSFERS_CACHE_TTL),
        }
    }
}

fn extract_bearer_token(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, token) = raw.split_once(' ')?;
    if scheme.eq_ignore_ascii_case("bearer") {
        let tok = token.trim();
        if !tok.is_empty() {
            return Some(tok);
        }
    }
    None
}

pub fn build_qbit_compat_config(cfg: &crate::config::StandaloneBtConfig) -> QbitCompatConfig {
    QbitCompatConfig {
        accepted_usernames: vec![cfg.qbit.username.clone()],
        case_insensitive_username: false,
        password: cfg.effective_qbit_password().cloned(),
        allow_anonymous: false,
        cookie_secure: cfg.qbit.cookie_secure,
        cookie_path: "/".to_string(),
    }
}

fn map_remote_fetch_err(e: MonarrError) -> (StatusCode, String) {
    let msg = monarr_core::secret::redact_embedded_urls(&e.to_string());
    let status = match e {
        MonarrError::Policy(_) => StatusCode::FORBIDDEN,
        MonarrError::Parse(_) | MonarrError::Config(_) => StatusCode::BAD_REQUEST,
        MonarrError::RateLimited { .. } => StatusCode::TOO_MANY_REQUESTS,
        MonarrError::Transfer { ref message, .. }
            if message.contains("exceeds") && message.contains("bytes") =>
        {
            StatusCode::PAYLOAD_TOO_LARGE
        }
        MonarrError::Network(_) | MonarrError::Transfer { .. } => StatusCode::BAD_GATEWAY,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, msg)
}

#[async_trait]
impl QbitCompatBackend for StandaloneQbitBackend {
    async fn effective_password(&self) -> Option<SecretString> {
        self.control
            .config
            .read()
            .await
            .effective_qbit_password()
            .cloned()
    }

    async fn fetch_remote_torrent_url(
        &self,
        url: &str,
        max_bytes: usize,
    ) -> Option<std::result::Result<Vec<u8>, (StatusCode, String)>> {
        let cfg = self.control.config.read().await.clone();
        if let Err(e) = check_tracker_and_daemon_url_policy(url, &cfg) {
            return Some(Err(map_remote_fetch_err(e)));
        }
        let res = monarr_bt::net_guard::fetch_url_bytes_guarded(
            url,
            &cfg.bt,
            &cfg.daemon.blocked_trackers,
            max_bytes,
            Duration::from_secs(30),
        )
        .await;
        Some(res.map_err(map_remote_fetch_err))
    }

    async fn check_preauthenticated_request(&self, headers: &HeaderMap) -> bool {
        let Some(presented) = extract_bearer_token(headers) else {
            return false;
        };
        let cfg = self.control.config.read().await;
        if !cfg.qbit.enabled {
            return false;
        }
        let Some(expected) = cfg.effective_qbit_password() else {
            return false;
        };
        constant_time_secret_eq(presented, expected.expose_secret())
    }

    async fn runtime_settings(&self) -> Result<QbitRuntimeSettings> {
        let cfg = self.control.config.read().await.clone();
        let listen_port = cfg
            .bt
            .listen_addr
            .trim()
            .rsplit_once(':')
            .and_then(|(_, p)| p.parse::<u16>().ok())
            .unwrap_or(6881);
        let download_roots = cfg.effective_download_roots();
        let download_dir = if !cfg.bt.download_dir.as_os_str().is_empty() {
            cfg.bt.download_dir.to_string_lossy().to_string()
        } else {
            download_roots[0].to_string_lossy().to_string()
        };
        Ok(QbitRuntimeSettings {
            download_dir,
            download_roots,
            listen_port,
            max_global_peers: 200,
            max_peers_per_torrent: cfg.bt.max_peers_per_torrent as u64,
            dht_enabled: cfg.bt.enable_dht_public,
            pex_enabled: cfg.bt.enable_pex_public,
            lsd_enabled: cfg.bt.enable_lsd_public,
        })
    }

    async fn patch_bt_preferences(&self, patch: QbitBtPrefsPatch) -> Result<()> {
        let mut bt_patch = serde_json::Map::new();
        if let Some(dir) = patch.download_dir {
            bt_patch.insert("download_dir".into(), json!(dir));
        }
        if let Some(b) = patch.enable_dht_public {
            bt_patch.insert("enable_dht_public".into(), json!(b));
        }
        if let Some(b) = patch.enable_pex_public {
            bt_patch.insert("enable_pex_public".into(), json!(b));
        }
        if let Some(b) = patch.enable_lsd_public {
            bt_patch.insert("enable_lsd_public".into(), json!(b));
        }
        if let Some(n) = patch.max_peers_per_torrent {
            bt_patch.insert("max_peers_per_torrent".into(), json!(n));
        }
        if !bt_patch.is_empty() {
            self.control
                .patch_config(json!({ "bt": Value::Object(bt_patch) }))
                .await?;
        }
        Ok(())
    }

    async fn check_download_url_policy(&self, url: &str) -> Result<()> {
        let cfg = self.control.config.read().await.clone();
        check_tracker_and_daemon_url_policy(url, &cfg)
    }

    async fn list_transfers_cached(&self) -> Result<Arc<Vec<TransferInfo>>> {
        self.transfers_cache.get(&self.control).await
    }

    async fn invalidate_transfers_cache(&self) {
        self.transfers_cache.invalidate().await;
    }

    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
        self.control.add_transfer(req).await
    }

    async fn control_transfer(
        &self,
        info_hash: &str,
        action: TransferAction,
        delete_policy: DeletePolicy,
    ) -> Result<()> {
        self.control
            .control_transfer(info_hash, action, delete_policy)
            .await
    }

    async fn inspect_transfer(&self, info_hash: &str) -> Result<Value> {
        self.control.inspect_transfer(info_hash).await
    }

    async fn tune_transfer(&self, info_hash: &str, patch: Value) -> Result<Value> {
        self.control.tune_transfer(info_hash, patch).await
    }

    async fn set_transfer_location(&self, info_hash: &str, path: &str) -> Result<Value> {
        self.control.set_transfer_location(info_hash, path).await
    }

    async fn set_transfer_file_priority(
        &self,
        info_hash: &str,
        file_ids: Vec<usize>,
        priority: u8,
    ) -> Result<Value> {
        self.control
            .set_transfer_file_priority(info_hash, file_ids, priority)
            .await
    }

    async fn edit_transfer_trackers(&self, info_hash: &str, req: Value) -> Result<Value> {
        self.control.edit_transfer_trackers(info_hash, req).await
    }

    async fn ban_transfer_peers(&self, peers: Vec<String>) -> Result<Value> {
        self.control.ban_transfer_peers(peers).await
    }

    async fn transfer_global_limits(&self, update: Option<Value>) -> Result<Value> {
        self.control.transfer_global_limits(update).await
    }

    async fn bt_native_telemetry(&self) -> Result<Value> {
        self.control.bt_native_telemetry().await
    }

    async fn bt_queue_prefs_get(&self) -> Result<Value> {
        self.control.bt_queue_prefs_get().await
    }

    async fn bt_queue_prefs_save(&self, prefs: Value) -> Result<Value> {
        self.control.bt_queue_prefs_save(prefs).await
    }
}

/// Bridges `QbitCompatBridge` calls directly to `StandaloneBtControlPlane::bt_*` methods.
pub struct StandaloneQbitBridge {
    control: Arc<StandaloneBtControlPlane>,
}

impl StandaloneQbitBridge {
    pub fn new(control: Arc<StandaloneBtControlPlane>) -> Self {
        Self { control }
    }
}

#[async_trait]
impl QbitCompatBridge for StandaloneQbitBridge {
    async fn export_torrent(&self, info_hash: &str) -> Result<Vec<u8>> {
        self.control.bt_export_torrent(info_hash).await
    }

    async fn reannounce_transfer(&self, info_hash: &str) -> Result<()> {
        self.control.bt_reannounce(info_hash).await?;
        Ok(())
    }

    async fn piece_states(&self, info_hash: &str) -> Result<Vec<u8>> {
        let val = self.control.bt_piece_states(info_hash).await?;
        let arr = val
            .get("pieces")
            .and_then(Value::as_array)
            .or_else(|| val.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(arr
            .into_iter()
            .filter_map(|v| v.as_u64().and_then(|n| u8::try_from(n).ok()))
            .collect())
    }

    async fn list_categories(&self) -> Result<Vec<QbitCategoryDto>> {
        let val = self.control.bt_list_categories().await?;
        let arr = val
            .get("categories")
            .and_then(Value::as_array)
            .or_else(|| val.as_array())
            .cloned()
            .unwrap_or_default();
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let Some(name) = item
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                continue;
            };
            let save_path = item
                .get("save_path")
                .or_else(|| item.get("savePath"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let download_path = item
                .get("download_path")
                .or_else(|| item.get("downloadPath"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(ToOwned::to_owned);
            out.push(QbitCategoryDto {
                name: name.to_string(),
                save_path,
                download_path,
            });
        }
        Ok(out)
    }

    async fn upsert_category(&self, category: QbitCategoryDto) -> Result<()> {
        // qBittorrent clients (*arr/cross-seed) may pass an empty savePath when creating a
        // category; default to the configured download root so path containment stays satisfied.
        let save_path = if category.save_path.trim().is_empty() {
            let cfg = self.control.config.read().await;
            cfg.effective_download_roots()[0]
                .to_string_lossy()
                .to_string()
        } else {
            category.save_path
        };
        self.control
            .bt_upsert_category(
                &category.name,
                &save_path,
                category.download_path.as_deref(),
            )
            .await?;
        Ok(())
    }

    async fn remove_categories(&self, names: Vec<String>) -> Result<()> {
        self.control.bt_remove_categories(names).await?;
        Ok(())
    }

    async fn list_tags(&self) -> Result<Vec<String>> {
        let val = self.control.bt_list_tags().await?;
        let arr = val
            .get("tags")
            .and_then(Value::as_array)
            .or_else(|| val.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(arr
            .into_iter()
            .filter_map(|v| {
                v.as_str()
                    .map(ToOwned::to_owned)
                    .or_else(|| v.get("name").and_then(Value::as_str).map(ToOwned::to_owned))
                    .or_else(|| v.get("tag").and_then(Value::as_str).map(ToOwned::to_owned))
            })
            .collect())
    }

    async fn create_tags(&self, tags: Vec<String>) -> Result<()> {
        self.control.bt_create_tags(tags).await?;
        Ok(())
    }

    async fn delete_tags(&self, tags: Vec<String>) -> Result<()> {
        self.control.bt_delete_tags(tags).await?;
        Ok(())
    }

    async fn set_queue_priority(&self, hashes: Vec<String>, op: QbitQueueOp) -> Result<()> {
        let op_str = match op {
            QbitQueueOp::Top => "top",
            QbitQueueOp::Bottom => "bottom",
            QbitQueueOp::Increase => "increase",
            QbitQueueOp::Decrease => "decrease",
        };
        for h in hashes {
            self.control.bt_set_queue_priority(&h, op_str).await?;
        }
        Ok(())
    }

    async fn rename_file(&self, info_hash: &str, old_path: &str, new_path: &str) -> Result<()> {
        self.control
            .bt_rename_file(info_hash, old_path, new_path)
            .await?;
        Ok(())
    }

    async fn rename_folder(&self, info_hash: &str, old_path: &str, new_path: &str) -> Result<()> {
        self.control
            .bt_rename_folder(info_hash, old_path, new_path)
            .await?;
        Ok(())
    }
}
