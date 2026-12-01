use async_trait::async_trait;
use base64::Engine as _;
use chrono::{DateTime, Utc};
use monarr_bt::metainfo::TorrentMetainfo;
use monarr_core::config::{ExternalClientsConfig, QbittorrentConfig, TransmissionConfig};
use monarr_core::{
    AddTransferRequest, DeletePolicy, Module, ModuleId, MonarrError, Result, TransferAction,
    TransferBackend, TransferBackendKind, TransferInfo, TransferSource, TransferState,
};
use reqwest::Client;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

// ---- qBittorrent WebUI API v2 Adapter ----

#[derive(Clone)]
pub struct QbittorrentBackend {
    cfg: QbittorrentConfig,
    http: Client,
}

#[derive(Debug, Deserialize)]
struct QbitTorrentJson {
    hash: String,
    name: String,
    state: String,
    #[serde(default)]
    category: String,
    #[serde(default)]
    tags: String,
    #[serde(default)]
    save_path: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    downloaded: u64,
    #[serde(default)]
    uploaded: u64,
    #[serde(default)]
    dlspeed: u64,
    #[serde(default)]
    upspeed: u64,
    #[serde(default)]
    progress: f64,
    #[serde(default)]
    ratio: f64,
    #[serde(default)]
    seeding_time: u64,
    #[serde(default)]
    added_on: i64,
    #[serde(default)]
    completion_on: i64,
    #[serde(default)]
    tracker: String,
}

impl QbittorrentBackend {
    pub fn new(cfg: QbittorrentConfig) -> Result<Self> {
        let http = Client::builder()
            .cookie_store(true)
            .timeout(Duration::from_secs(20))
            .user_agent("Monarr/0.1.0")
            .build()
            .map_err(|e| MonarrError::Network(e.to_string()))?;
        Ok(Self { cfg, http })
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}{path}", self.cfg.url.trim_end_matches('/'))
    }

    async fn login(&self) -> Result<()> {
        let resp = self
            .http
            .post(self.endpoint("/api/v2/auth/login"))
            .form(&[
                ("username", self.cfg.username.as_str()),
                ("password", self.cfg.password.expose_secret()),
            ])
            .send()
            .await
            .map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("login request failed: {e}"),
            })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("login HTTP {}", resp.status()),
            });
        }
        let body = resp.text().await.unwrap_or_default();
        if body.trim().eq_ignore_ascii_case("Fails.") {
            return Err(MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: "invalid qBittorrent credentials".into(),
            });
        }
        Ok(())
    }

    fn map_state(s: &str) -> TransferState {
        match s {
            "downloading" | "metaDL" | "forcedDL" | "stalledDL" => TransferState::Downloading,
            "uploading" | "forcedUP" | "stalledUP" => TransferState::Seeding,
            "pausedDL" | "pausedUP" | "stoppedDL" | "stoppedUP" => TransferState::Paused,
            "checkingDL" | "checkingUP" | "checkingResumeData" => TransferState::Checking,
            "error" | "missingFiles" => TransferState::Error,
            _ => TransferState::Queued,
        }
    }

    fn to_transfer_info(q: QbitTorrentJson) -> TransferInfo {
        let tracker_domain = url::Url::parse(&q.tracker)
            .ok()
            .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()));
        let tags = q
            .tags
            .split(',')
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();
        TransferInfo {
            id: q.hash.to_ascii_lowercase(),
            info_hash: q.hash.to_ascii_lowercase(),
            name: q.name,
            backend: TransferBackendKind::Qbittorrent,
            state: Self::map_state(&q.state),
            is_private: tracker_domain.is_some(),
            tracker_domain,
            tracker_status: None,
            category: if q.category.is_empty() {
                None
            } else {
                Some(q.category)
            },
            tags,
            save_path: PathBuf::from(q.save_path),
            total_bytes: q.size,
            downloaded_bytes: q.downloaded,
            uploaded_bytes: q.uploaded,
            download_rate_bps: q.dlspeed,
            upload_rate_bps: q.upspeed,
            progress: q.progress,
            ratio: q.ratio,
            seed_time_secs: q.seeding_time,
            added_at: DateTime::from_timestamp(q.added_on, 0).unwrap_or_else(Utc::now),
            completed_at: if q.completion_on > 0 {
                DateTime::from_timestamp(q.completion_on, 0)
            } else {
                None
            },
            files: Vec::new(),
        }
    }
}

#[async_trait]
impl TransferBackend for QbittorrentBackend {
    fn kind(&self) -> TransferBackendKind {
        TransferBackendKind::Qbittorrent
    }

    fn name(&self) -> &str {
        "qbittorrent"
    }

    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        self.login().await?;
        let resp = self
            .http
            .get(self.endpoint("/api/v2/torrents/info"))
            .send()
            .await
            .map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: e.to_string(),
            })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("torrents/info HTTP {}", resp.status()),
            });
        }
        let rows: Vec<QbitTorrentJson> = resp.json().await.map_err(|e| MonarrError::Transfer {
            backend: "qbittorrent".into(),
            message: format!("invalid JSON from qBittorrent: {e}"),
        })?;
        Ok(rows.into_iter().map(Self::to_transfer_info).collect())
    }

    async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
        let all = self.list_transfers().await?;
        let needle = info_hash.to_ascii_lowercase();
        Ok(all.into_iter().find(|t| t.info_hash == needle))
    }

    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
        self.login().await?;
        let mut form = reqwest::multipart::Form::new();
        let (expected_hash, name_hint, is_private, tracker_domain, total_size) = match &req.source {
            TransferSource::TorrentBytes(raw) => {
                let meta = TorrentMetainfo::from_bytes(raw)?;
                let part = reqwest::multipart::Part::bytes(raw.clone())
                    .file_name(format!("{}.torrent", meta.info_hash_v1_hex))
                    .mime_str("application/x-bittorrent")
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                form = form.part("torrents", part);
                (
                    meta.info_hash_v1_hex.clone(),
                    meta.name.clone(),
                    meta.is_private,
                    meta.tracker_domain(),
                    meta.total_size,
                )
            }
            TransferSource::Magnet(uri) => {
                form = form.text("urls", uri.clone());
                ("pending-magnet".to_string(), uri.clone(), false, None, 0)
            }
            TransferSource::NzbBytes(_) => {
                return Err(MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: "qBittorrent cannot accept NZB files".into(),
                });
            }
        };

        if let Some(save) = &req.save_path {
            form = form.text("savepath", save.to_string_lossy().to_string());
        }
        if let Some(cat) = req.category.as_ref().or(self.cfg.default_category.as_ref()) {
            form = form.text("category", cat.clone());
        }
        if !req.tags.is_empty() {
            form = form.text("tags", req.tags.join(","));
        }
        if req.paused {
            form = form.text("paused", "true");
        }
        if req.skip_hash_check {
            form = form.text("skip_checking", "true");
        }

        let resp = self
            .http
            .post(self.endpoint("/api/v2/torrents/add"))
            .multipart(form)
            .send()
            .await
            .map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: e.to_string(),
            })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("torrents/add HTTP {}", resp.status()),
            });
        }

        Ok(TransferInfo {
            id: expected_hash.clone(),
            info_hash: expected_hash,
            name: name_hint,
            backend: TransferBackendKind::Qbittorrent,
            state: if req.paused {
                TransferState::Paused
            } else {
                TransferState::Queued
            },
            is_private,
            tracker_domain,
            tracker_status: None,
            category: req.category,
            tags: req.tags,
            save_path: req.save_path.unwrap_or_default(),
            total_bytes: total_size,
            downloaded_bytes: 0,
            uploaded_bytes: 0,
            download_rate_bps: 0,
            upload_rate_bps: 0,
            progress: 0.0,
            ratio: 0.0,
            seed_time_secs: 0,
            added_at: Utc::now(),
            completed_at: None,
            files: Vec::new(),
        })
    }

    async fn control_transfer(
        &self,
        info_hash: &str,
        action: TransferAction,
        delete_policy: DeletePolicy,
    ) -> Result<()> {
        self.login().await?;
        let (path, extra) = match action {
            TransferAction::Pause => ("/api/v2/torrents/pause", None),
            TransferAction::Resume => ("/api/v2/torrents/resume", None),
            TransferAction::Recheck => ("/api/v2/torrents/recheck", None),
            TransferAction::Remove => {
                // SafeHardlink & TorrentOnly never ask qBittorrent to blindly delete files on disk;
                // only explicit ForceDelete sets deleteFiles=true.
                let del_files = match delete_policy {
                    DeletePolicy::ForceDelete => "true",
                    DeletePolicy::SafeHardlink | DeletePolicy::TorrentOnly => "false",
                };
                ("/api/v2/torrents/delete", Some(("deleteFiles", del_files)))
            }
        };
        let mut params = vec![("hashes", info_hash)];
        if let Some(pair) = extra {
            params.push(pair);
        }
        let resp = self
            .http
            .post(self.endpoint(path))
            .form(&params)
            .send()
            .await
            .map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: e.to_string(),
            })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("{path} HTTP {}", resp.status()),
            });
        }
        Ok(())
    }

    async fn health_check(&self) -> Result<()> {
        self.login().await
    }
}

// ---- Transmission JSON-RPC Adapter ----

#[derive(Clone)]
pub struct TransmissionBackend {
    cfg: TransmissionConfig,
    http: Client,
    session_id: Arc<RwLock<String>>,
}

impl TransmissionBackend {
    pub fn new(cfg: TransmissionConfig) -> Result<Self> {
        let http = Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent("Monarr/0.1.0")
            .build()
            .map_err(|e| MonarrError::Network(e.to_string()))?;
        Ok(Self {
            cfg,
            http,
            session_id: Arc::new(RwLock::new(String::new())),
        })
    }

    async fn rpc_call(
        &self,
        method: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let payload = serde_json::json!({
            "method": method,
            "arguments": arguments,
        });

        for attempt in 0..2 {
            let sid = self.session_id.read().await.clone();
            let mut req = self.http.post(&self.cfg.url).json(&payload);
            if !sid.is_empty() {
                req = req.header("X-Transmission-Session-Id", sid);
            }
            if let Some(user) = &self.cfg.username {
                req = req.basic_auth(user, self.cfg.password.as_ref().map(|p| p.expose_secret()));
            }
            let resp = req.send().await.map_err(|e| MonarrError::Transfer {
                backend: "transmission".into(),
                message: e.to_string(),
            })?;

            if resp.status().as_u16() == 409 && attempt == 0 {
                if let Some(hdr) = resp.headers().get("X-Transmission-Session-Id") {
                    if let Ok(new_sid) = hdr.to_str() {
                        *self.session_id.write().await = new_sid.to_string();
                        continue;
                    }
                }
            }

            if !resp.status().is_success() {
                return Err(MonarrError::Transfer {
                    backend: "transmission".into(),
                    message: format!("RPC HTTP {}", resp.status()),
                });
            }

            let json: serde_json::Value = resp.json().await.map_err(|e| MonarrError::Transfer {
                backend: "transmission".into(),
                message: e.to_string(),
            })?;
            if json.get("result").and_then(|v| v.as_str()) != Some("success") {
                return Err(MonarrError::Transfer {
                    backend: "transmission".into(),
                    message: format!("RPC error: {}", json["result"]),
                });
            }
            return Ok(json["arguments"].clone());
        }

        Err(MonarrError::Transfer {
            backend: "transmission".into(),
            message: "failed Transmission 409 session handshake".into(),
        })
    }
}

#[async_trait]
impl TransferBackend for TransmissionBackend {
    fn kind(&self) -> TransferBackendKind {
        TransferBackendKind::Transmission
    }

    fn name(&self) -> &str {
        "transmission"
    }

    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        let args = self
            .rpc_call(
                "torrent-get",
                serde_json::json!({
                    "fields": [
                        "hashString", "name", "status", "downloadDir", "totalSize",
                        "downloadedEver", "uploadedEver", "rateDownload", "rateUpload",
                        "percentDone", "uploadRatio", "secondsSeeding", "addedDate",
                        "doneDate", "isPrivate", "labels"
                    ]
                }),
            )
            .await?;
        let mut out = Vec::new();
        if let Some(list) = args.get("torrents").and_then(|t| t.as_array()) {
            for t in list {
                let hash = t["hashString"]
                    .as_str()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                let status_code = t["status"].as_i64().unwrap_or(0);
                let state = match status_code {
                    0 => TransferState::Paused,
                    1 | 2 => TransferState::Checking,
                    3 | 4 => TransferState::Downloading,
                    5 | 6 => TransferState::Seeding,
                    _ => TransferState::Queued,
                };
                out.push(TransferInfo {
                    id: hash.clone(),
                    info_hash: hash,
                    name: t["name"].as_str().unwrap_or_default().to_string(),
                    backend: TransferBackendKind::Transmission,
                    state,
                    is_private: t["isPrivate"].as_bool().unwrap_or(false),
                    tracker_domain: None,
                    tracker_status: None,
                    category: None,
                    tags: t["labels"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                                .collect()
                        })
                        .unwrap_or_default(),
                    save_path: PathBuf::from(t["downloadDir"].as_str().unwrap_or_default()),
                    total_bytes: t["totalSize"].as_u64().unwrap_or(0),
                    downloaded_bytes: t["downloadedEver"].as_u64().unwrap_or(0),
                    uploaded_bytes: t["uploadedEver"].as_u64().unwrap_or(0),
                    download_rate_bps: t["rateDownload"].as_u64().unwrap_or(0),
                    upload_rate_bps: t["rateUpload"].as_u64().unwrap_or(0),
                    progress: t["percentDone"].as_f64().unwrap_or(0.0),
                    ratio: t["uploadRatio"].as_f64().unwrap_or(0.0),
                    seed_time_secs: t["secondsSeeding"].as_u64().unwrap_or(0),
                    added_at: DateTime::from_timestamp(t["addedDate"].as_i64().unwrap_or(0), 0)
                        .unwrap_or_else(Utc::now),
                    completed_at: t["doneDate"]
                        .as_i64()
                        .filter(|&v| v > 0)
                        .and_then(|v| DateTime::from_timestamp(v, 0)),
                    files: Vec::new(),
                });
            }
        }
        Ok(out)
    }

    async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
        let all = self.list_transfers().await?;
        let needle = info_hash.to_ascii_lowercase();
        Ok(all.into_iter().find(|t| t.info_hash == needle))
    }

    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
        let mut args = serde_json::Map::new();
        args.insert("paused".into(), serde_json::Value::Bool(req.paused));
        if let Some(save) = &req.save_path {
            args.insert(
                "download-dir".into(),
                serde_json::Value::String(save.to_string_lossy().to_string()),
            );
        }
        match &req.source {
            TransferSource::TorrentBytes(raw) => {
                args.insert(
                    "metainfo".into(),
                    serde_json::Value::String(
                        base64::engine::general_purpose::STANDARD.encode(raw),
                    ),
                );
            }
            TransferSource::Magnet(uri) => {
                args.insert("filename".into(), serde_json::Value::String(uri.clone()));
            }
            TransferSource::NzbBytes(_) => {
                return Err(MonarrError::Transfer {
                    backend: "transmission".into(),
                    message: "Transmission cannot accept NZB files".into(),
                });
            }
        }
        let res = self
            .rpc_call("torrent-add", serde_json::Value::Object(args))
            .await?;
        let added = res
            .get("torrent-added")
            .or_else(|| res.get("torrent-duplicate"))
            .cloned()
            .unwrap_or_default();
        let hash = added["hashString"]
            .as_str()
            .unwrap_or("pending")
            .to_ascii_lowercase();
        let name = added["name"].as_str().unwrap_or("unknown").to_string();
        Ok(TransferInfo {
            id: hash.clone(),
            info_hash: hash,
            name,
            backend: TransferBackendKind::Transmission,
            state: if req.paused {
                TransferState::Paused
            } else {
                TransferState::Queued
            },
            is_private: false,
            tracker_domain: None,
            tracker_status: None,
            category: req.category,
            tags: req.tags,
            save_path: req.save_path.unwrap_or_default(),
            total_bytes: 0,
            downloaded_bytes: 0,
            uploaded_bytes: 0,
            download_rate_bps: 0,
            upload_rate_bps: 0,
            progress: 0.0,
            ratio: 0.0,
            seed_time_secs: 0,
            added_at: Utc::now(),
            completed_at: None,
            files: Vec::new(),
        })
    }

    async fn control_transfer(
        &self,
        info_hash: &str,
        action: TransferAction,
        delete_policy: DeletePolicy,
    ) -> Result<()> {
        let method = match action {
            TransferAction::Pause => "torrent-stop",
            TransferAction::Resume => "torrent-start",
            TransferAction::Recheck => "torrent-verify",
            TransferAction::Remove => "torrent-remove",
        };
        let mut args = serde_json::json!({ "ids": [info_hash] });
        if action == TransferAction::Remove {
            let delete_local = matches!(delete_policy, DeletePolicy::ForceDelete);
            args["delete-local-data"] = serde_json::Value::Bool(delete_local);
        }
        let _ = self.rpc_call(method, args).await?;
        Ok(())
    }

    async fn health_check(&self) -> Result<()> {
        let _ = self.rpc_call("session-get", serde_json::json!({})).await?;
        Ok(())
    }
}

// ---- Unified TransferRouter (Dual-Mode Native BT + External Adapters + Usenet) ----

#[derive(Clone)]
pub struct TransferRouter {
    cfg: ExternalClientsConfig,
    backends: Arc<RwLock<BTreeMap<TransferBackendKind, Arc<dyn TransferBackend>>>>,
}

impl TransferRouter {
    pub fn new(cfg: ExternalClientsConfig) -> Self {
        Self {
            cfg,
            backends: Arc::new(RwLock::new(BTreeMap::new())),
        }
    }

    pub async fn register_backend(&self, backend: Arc<dyn TransferBackend>) {
        self.backends.write().await.insert(backend.kind(), backend);
    }

    pub async fn registered_kinds(&self) -> Vec<TransferBackendKind> {
        self.backends.read().await.keys().copied().collect()
    }

    pub fn select_backend_kind(&self, req: &AddTransferRequest) -> TransferBackendKind {
        if matches!(req.source, TransferSource::NzbBytes(_)) {
            return TransferBackendKind::Usenet;
        }
        if let Some(pref) = req.preferred_backend {
            return pref;
        }
        let tracker_domain = req.tracker_hint.clone().or_else(|| {
            if let TransferSource::TorrentBytes(raw) = &req.source {
                TorrentMetainfo::from_bytes(raw)
                    .ok()
                    .and_then(|m| m.tracker_domain())
            } else {
                None
            }
        });
        if let Some(domain) = tracker_domain {
            let d_low = domain.to_ascii_lowercase();
            for (pattern, kind) in &self.cfg.tracker_routes {
                if d_low.contains(&pattern.to_ascii_lowercase()) {
                    return *kind;
                }
            }
        }
        self.cfg.default_backend
    }
}

#[async_trait]
impl TransferBackend for TransferRouter {
    fn kind(&self) -> TransferBackendKind {
        self.cfg.default_backend
    }

    fn name(&self) -> &str {
        "transfer_router"
    }

    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        let backends: Vec<Arc<dyn TransferBackend>> =
            self.backends.read().await.values().cloned().collect();
        let mut all = Vec::new();
        for b in backends {
            match b.list_transfers().await {
                Ok(mut items) => all.append(&mut items),
                Err(e) => {
                    warn!(backend = %b.name(), error = %e, "backend list_transfers failed (isolated)");
                }
            }
        }
        Ok(all)
    }

    async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
        let backends: Vec<Arc<dyn TransferBackend>> =
            self.backends.read().await.values().cloned().collect();
        for b in backends {
            if let Ok(Some(found)) = b.get_transfer(info_hash).await {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
        let target_kind = self.select_backend_kind(&req);
        let guard = self.backends.read().await;
        let backend = guard
            .get(&target_kind)
            .or_else(|| guard.values().next())
            .cloned()
            .ok_or_else(|| MonarrError::Transfer {
                backend: "router".into(),
                message: format!("no transfer backend registered for {target_kind}"),
            })?;
        drop(guard);
        backend.add_transfer(req).await
    }

    async fn control_transfer(
        &self,
        info_hash: &str,
        action: TransferAction,
        delete_policy: DeletePolicy,
    ) -> Result<()> {
        let backends: Vec<Arc<dyn TransferBackend>> =
            self.backends.read().await.values().cloned().collect();
        for b in backends {
            if let Ok(Some(_)) = b.get_transfer(info_hash).await {
                return b.control_transfer(info_hash, action, delete_policy).await;
            }
        }
        Err(MonarrError::NotFound(format!(
            "transfer '{info_hash}' not found on any active backend"
        )))
    }

    async fn health_check(&self) -> Result<()> {
        let backends: Vec<Arc<dyn TransferBackend>> =
            self.backends.read().await.values().cloned().collect();
        if backends.is_empty() {
            return Err(MonarrError::Transfer {
                backend: "router".into(),
                message: "no transfer backends registered".into(),
            });
        }
        Ok(())
    }
}

/// Module wrapper for external BT client adapters (`ModuleId::BtExternal`).
#[derive(Clone)]
pub struct ExternalClientsModule {
    router: TransferRouter,
}

impl ExternalClientsModule {
    pub fn new(router: TransferRouter) -> Self {
        Self { router }
    }
}

#[async_trait]
impl Module for ExternalClientsModule {
    fn id(&self) -> ModuleId {
        ModuleId::BtExternal
    }

    fn display_name(&self) -> &'static str {
        "External BitTorrent Adapters"
    }

    fn description(&self) -> &'static str {
        "qBittorrent WebUI v2 and Transmission JSON-RPC adapters for strict-whitelist private trackers"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        let kinds = self.router.registered_kinds().await;
        debug!(backends = ?kinds, "external clients module active");
        cancel.cancelled().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        http::{HeaderMap, StatusCode},
        routing::{get, post},
        Json, Router,
    };
    use monarr_core::SecretString;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn qbittorrent_adapter_logs_in_and_lists_torrents() {
        let app = Router::new()
            .route("/api/v2/auth/login", post(|| async { "Ok." }))
            .route(
                "/api/v2/torrents/info",
                get(|| async {
                    Json(serde_json::json!([{
                        "hash": "0123456789abcdef0123456789abcdef01234567",
                        "name": "Example.Movie.2024.1080p",
                        "state": "uploading",
                        "category": "radarr",
                        "tags": "ptp,hd",
                        "save_path": "/data/downloads",
                        "size": 1000000,
                        "downloaded": 1000000,
                        "uploaded": 2500000,
                        "progress": 1.0,
                        "ratio": 2.5,
                        "seeding_time": 100000,
                        "tracker": "https://passthepopcorn.me/announce"
                    }]))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = QbittorrentBackend::new(QbittorrentConfig {
            url: format!("http://{addr}"),
            username: "admin".into(),
            password: SecretString::new("pass"),
            default_category: None,
        })
        .unwrap();

        let list = client.list_transfers().await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].backend, TransferBackendKind::Qbittorrent);
        assert_eq!(list[0].tracker_domain.as_deref(), Some("passthepopcorn.me"));
        assert_eq!(list[0].ratio, 2.5);
    }

    #[tokio::test]
    async fn transmission_adapter_handles_409_session_handshake() {
        let app = Router::new().route(
            "/transmission/rpc",
            post(|headers: HeaderMap| async move {
                if headers.get("X-Transmission-Session-Id").is_none() {
                    let mut h = HeaderMap::new();
                    h.insert("X-Transmission-Session-Id", "sess-xyz".parse().unwrap());
                    return (StatusCode::CONFLICT, h, Json(serde_json::json!({})));
                }
                (
                    StatusCode::OK,
                    HeaderMap::new(),
                    Json(serde_json::json!({
                        "result": "success",
                        "arguments": {
                            "torrents": [{
                                "hashString": "aaaa1111bbbb2222cccc3333dddd4444eeee5555",
                                "name": "Test.Show.S01",
                                "status": 6,
                                "downloadDir": "/downloads",
                                "totalSize": 5000,
                                "downloadedEver": 5000,
                                "uploadedEver": 10000,
                                "percentDone": 1.0,
                                "uploadRatio": 2.0,
                                "secondsSeeding": 3600,
                                "isPrivate": true
                            }]
                        }
                    })),
                )
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let tr = TransmissionBackend::new(TransmissionConfig {
            url: format!("http://{addr}/transmission/rpc"),
            username: None,
            password: None,
        })
        .unwrap();

        let list = tr.list_transfers().await.unwrap();
        assert_eq!(list.len(), 1);
        assert!(list[0].is_private);
        assert_eq!(list[0].state, TransferState::Seeding);
    }

    #[test]
    fn router_selects_external_client_for_strict_private_tracker_domains() {
        let mut routes = BTreeMap::new();
        routes.insert(
            "passthepopcorn.me".to_string(),
            TransferBackendKind::Qbittorrent,
        );
        let router = TransferRouter::new(ExternalClientsConfig {
            default_backend: TransferBackendKind::NativeBt,
            tracker_routes: routes,
            qbittorrent: None,
            transmission: None,
        });

        let req_ptp = AddTransferRequest {
            source: TransferSource::Magnet(
                "magnet:?xt=urn:btih:0000000000000000000000000000000000000000".into(),
            ),
            save_path: None,
            category: None,
            tags: vec![],
            paused: false,
            skip_hash_check: false,
            preferred_backend: None,
            tracker_hint: Some("please.passthepopcorn.me".into()),
        };
        assert_eq!(
            router.select_backend_kind(&req_ptp),
            TransferBackendKind::Qbittorrent
        );

        let req_other = AddTransferRequest {
            tracker_hint: Some("open.tracker.org".into()),
            ..req_ptp
        };
        assert_eq!(
            router.select_backend_kind(&req_other),
            TransferBackendKind::NativeBt
        );
    }
}
