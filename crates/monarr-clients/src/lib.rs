use async_trait::async_trait;
use base64::Engine as _;
use chrono::{DateTime, Utc};
use futures::stream::{self, StreamExt};
use monarr_bt::metainfo::TorrentMetainfo;
use monarr_core::config::{ExternalClientsConfig, QbittorrentConfig, TransmissionConfig};
use monarr_core::{
    AddTransferRequest, ClientVersionInfo, DeletePolicy, Module, ModuleId, MonarrError, Result,
    TransferAction, TransferBackend, TransferBackendKind, TransferFile, TransferInfo,
    TransferSource, TransferState,
};
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

const VERSION_CACHE_TTL: Duration = Duration::from_secs(300);

type QbitFileCache = Arc<RwLock<HashMap<(String, PathBuf), Vec<TransferFile>>>>;
type QbitVersionCache = Arc<RwLock<Option<(Instant, ClientVersionInfo)>>>;

// ---- qBittorrent WebUI API v2 Adapter ----

#[derive(Clone)]
pub struct QbittorrentBackend {
    cfg: QbittorrentConfig,
    http: Client,
    file_cache: QbitFileCache,
    version_cache: QbitVersionCache,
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
    content_path: String,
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

#[derive(Debug, Deserialize)]
struct QbitFileJson {
    name: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    progress: f64,
}

#[derive(Debug, Deserialize)]
struct QbitTrackerJson {
    #[serde(default)]
    url: String,
    #[serde(default)]
    status: i64,
    #[serde(default)]
    tier: serde_json::Value,
    #[serde(default)]
    msg: String,
}

#[derive(Debug, Deserialize)]
struct QbitBuildInfoJson {
    #[serde(default)]
    libtorrent: Option<String>,
}

fn parse_tracker_tier(val: &serde_json::Value) -> Option<i64> {
    if let Some(n) = val.as_i64() {
        Some(n)
    } else if let Some(s) = val.as_str() {
        s.trim().parse::<i64>().ok()
    } else {
        None
    }
}

impl QbittorrentBackend {
    pub fn new(cfg: QbittorrentConfig) -> Result<Self> {
        let http = Client::builder()
            .cookie_store(true)
            .pool_max_idle_per_host(cfg.audit_concurrency.clamp(1, 8))
            .timeout(Duration::from_secs(20))
            .user_agent("Monarr/0.1.0")
            .build()
            .map_err(|e| MonarrError::Network(e.to_string()))?;
        Ok(Self {
            cfg,
            http,
            file_cache: Arc::new(RwLock::new(HashMap::new())),
            version_cache: Arc::new(RwLock::new(None)),
        })
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}{path}", self.cfg.url.trim_end_matches('/'))
    }

    async fn ensure_auth(&self) -> Result<()> {
        if self.cfg.username.is_empty() && self.cfg.password.is_empty() {
            return Ok(());
        }
        self.login().await
    }

    async fn get_json_or_text_with_retry(&self, path: &str) -> Result<String> {
        let url = self.endpoint(path);
        for attempt in 0..2 {
            let resp = self
                .http
                .get(&url)
                .send()
                .await
                .map_err(|e| MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: e.to_string(),
                })?;
            if resp.status() == StatusCode::FORBIDDEN && attempt == 0 {
                self.login().await?;
                continue;
            }
            if !resp.status().is_success() {
                return Err(MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: format!("{path} HTTP {}", resp.status()),
                });
            }
            return resp.text().await.map_err(|e| MonarrError::Transfer {
                backend: "qbittorrent".into(),
                message: format!("{path} body read failed: {e}"),
            });
        }
        Err(MonarrError::Transfer {
            backend: "qbittorrent".into(),
            message: format!("{path} failed after auth retry"),
        })
    }

    async fn fetch_client_version(&self) -> Result<ClientVersionInfo> {
        self.ensure_auth().await?;
        let app_version = self
            .get_json_or_text_with_retry("/api/v2/app/version")
            .await?
            .trim()
            .to_string();
        let api_version = self
            .get_json_or_text_with_retry("/api/v2/app/webapiVersion")
            .await
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let engine_version = match self
            .get_json_or_text_with_retry("/api/v2/app/buildInfo")
            .await
        {
            Ok(body) => serde_json::from_str::<QbitBuildInfoJson>(&body)
                .ok()
                .and_then(|b| b.libtorrent)
                .map(|lt| lt.trim().to_string())
                .filter(|lt| !lt.is_empty())
                .map(|lt| format!("libtorrent {lt}")),
            Err(_) => None,
        };
        let client_name = match &self.cfg.id {
            Some(id) if !id.trim().is_empty() => format!("qBittorrent ({})", id.trim()),
            _ => "qBittorrent".to_string(),
        };
        Ok(ClientVersionInfo {
            backend: TransferBackendKind::Qbittorrent,
            client_name,
            app_version: if app_version.is_empty() {
                "unknown".into()
            } else {
                app_version
            },
            api_version,
            engine_version,
            read_only: self.cfg.read_only,
            reachable: true,
            error: None,
        })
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
        let files = if q.content_path.is_empty() {
            Vec::new()
        } else {
            vec![TransferFile {
                path: PathBuf::from(&q.content_path),
                size_bytes: q.size,
                progress: q.progress,
            }]
        };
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
            files,
        }
    }

    async fn fetch_and_cache_files(
        &self,
        info_hash: &str,
        save_path: &std::path::Path,
        progress: f64,
    ) -> Option<Vec<TransferFile>> {
        let path = format!("/api/v2/torrents/files?hash={info_hash}");
        let body = match self.get_json_or_text_with_retry(&path).await {
            Ok(body) => body,
            Err(e) => {
                warn!(hash = %info_hash, error = %e, "qBittorrent /torrents/files failed (isolated)");
                return None;
            }
        };
        let rows: Vec<QbitFileJson> = match serde_json::from_str(&body) {
            Ok(rows) => rows,
            Err(e) => {
                warn!(hash = %info_hash, error = %e, "qBittorrent /torrents/files invalid JSON (isolated)");
                return None;
            }
        };
        let files: Vec<TransferFile> = rows
            .into_iter()
            .map(|f| TransferFile {
                path: save_path.join(&f.name),
                size_bytes: f.size,
                progress: f.progress,
            })
            .collect();
        if progress >= 1.0 && !files.is_empty() {
            self.file_cache.write().await.insert(
                (info_hash.to_string(), save_path.to_path_buf()),
                files.clone(),
            );
        }
        if files.is_empty() {
            None
        } else {
            Some(files)
        }
    }

    async fn fetch_tracker_details(&self, info_hash: &str) -> (Option<String>, Option<String>) {
        let path = format!("/api/v2/torrents/trackers?hash={info_hash}");
        let body = match self.get_json_or_text_with_retry(&path).await {
            Ok(body) => body,
            Err(e) => {
                warn!(hash = %info_hash, error = %e, "qBittorrent /torrents/trackers failed (isolated)");
                return (None, None);
            }
        };
        let rows: Vec<QbitTrackerJson> = match serde_json::from_str(&body) {
            Ok(rows) => rows,
            Err(e) => {
                warn!(hash = %info_hash, error = %e, "qBittorrent /torrents/trackers invalid JSON (isolated)");
                return (None, None);
            }
        };

        let mut fallback_domain: Option<String> = None;
        let mut non_working_msg: Option<String> = None;
        let mut any_msg: Option<String> = None;

        for tr in rows {
            if tr.url.starts_with("**[")
                || parse_tracker_tier(&tr.tier).is_some_and(|tier| tier < 0)
            {
                continue;
            }
            if fallback_domain.is_none() {
                fallback_domain = url::Url::parse(&tr.url)
                    .ok()
                    .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()));
            }
            let msg = tr.msg.trim();
            if !msg.is_empty() {
                if tr.status != 2 && non_working_msg.is_none() {
                    non_working_msg = Some(msg.to_string());
                }
                if any_msg.is_none() {
                    any_msg = Some(msg.to_string());
                }
            }
        }

        (fallback_domain, non_working_msg.or(any_msg))
    }
}

#[async_trait]
impl TransferBackend for QbittorrentBackend {
    fn kind(&self) -> TransferBackendKind {
        TransferBackendKind::Qbittorrent
    }

    fn name(&self) -> &str {
        self.cfg
            .id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("qbittorrent")
    }

    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        self.ensure_auth().await?;
        let body = self
            .get_json_or_text_with_retry("/api/v2/torrents/info")
            .await?;
        let rows: Vec<QbitTorrentJson> =
            serde_json::from_str(&body).map_err(|e| MonarrError::Transfer {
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
        if self.cfg.read_only {
            return Err(MonarrError::Policy(
                "backend is configured read_only; mutation refused".into(),
            ));
        }
        self.ensure_auth().await?;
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
        if self.cfg.read_only {
            return Err(MonarrError::Policy(
                "backend is configured read_only; mutation refused".into(),
            ));
        }
        self.ensure_auth().await?;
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
        for attempt in 0..2 {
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
            if resp.status() == StatusCode::FORBIDDEN && attempt == 0 {
                self.login().await?;
                continue;
            }
            if !resp.status().is_success() {
                return Err(MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: format!("{path} HTTP {}", resp.status()),
                });
            }
            return Ok(());
        }
        Ok(())
    }

    async fn reannounce_transfer(&self, info_hash: &str) -> Result<()> {
        if self.cfg.read_only {
            return Err(MonarrError::Policy(
                "backend is configured read_only; reannounce refused".into(),
            ));
        }
        self.ensure_auth().await?;
        for attempt in 0..2 {
            let resp = self
                .http
                .post(self.endpoint("/api/v2/torrents/reannounce"))
                .form(&[("hashes", info_hash)])
                .send()
                .await
                .map_err(|e| MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: e.to_string(),
                })?;
            if resp.status() == StatusCode::FORBIDDEN && attempt == 0 {
                self.login().await?;
                continue;
            }
            if !resp.status().is_success() {
                return Err(MonarrError::Transfer {
                    backend: "qbittorrent".into(),
                    message: format!("/api/v2/torrents/reannounce HTTP {}", resp.status()),
                });
            }
            return Ok(());
        }
        Ok(())
    }

    async fn health_check(&self) -> Result<()> {
        self.ensure_auth().await?;
        self.get_json_or_text_with_retry("/api/v2/app/version")
            .await
            .map(|_| ())
    }

    async fn client_version(&self) -> Option<ClientVersionInfo> {
        {
            let guard = self.version_cache.read().await;
            if let Some((cached_at, info)) = guard.as_ref() {
                if cached_at.elapsed() < VERSION_CACHE_TTL {
                    return Some(info.clone());
                }
            }
        }

        match self.fetch_client_version().await {
            Ok(info) => {
                *self.version_cache.write().await = Some((Instant::now(), info.clone()));
                Some(info)
            }
            Err(e) => {
                let client_name = match &self.cfg.id {
                    Some(id) if !id.trim().is_empty() => format!("qBittorrent ({})", id.trim()),
                    _ => "qBittorrent".to_string(),
                };
                Some(ClientVersionInfo {
                    backend: TransferBackendKind::Qbittorrent,
                    client_name,
                    app_version: "unknown".into(),
                    api_version: None,
                    engine_version: None,
                    read_only: self.cfg.read_only,
                    reachable: false,
                    error: Some(e.to_string()),
                })
            }
        }
    }

    async fn hydrate_transfer_details(&self, transfers: &mut [TransferInfo]) -> Result<()> {
        let items: Vec<(usize, String, PathBuf, f64)> = transfers
            .iter()
            .enumerate()
            .filter(|(_, t)| t.backend == TransferBackendKind::Qbittorrent)
            .map(|(idx, t)| (idx, t.info_hash.clone(), t.save_path.clone(), t.progress))
            .collect();
        if items.is_empty() {
            return Ok(());
        }

        self.ensure_auth().await?;

        let concurrency = self.cfg.audit_concurrency.clamp(1, 8);
        let results = stream::iter(items)
            .map(|(idx, info_hash, save_path, progress)| async move {
                let files = if progress >= 1.0 {
                    let cache_key = (info_hash.clone(), save_path.clone());
                    let cached = self.file_cache.read().await.get(&cache_key).cloned();
                    if let Some(files) = cached {
                        Some(files)
                    } else {
                        self.fetch_and_cache_files(&info_hash, &save_path, progress)
                            .await
                    }
                } else {
                    self.fetch_and_cache_files(&info_hash, &save_path, progress)
                        .await
                };
                let (fallback_domain, tracker_status) =
                    self.fetch_tracker_details(&info_hash).await;
                (idx, files, fallback_domain, tracker_status)
            })
            .buffer_unordered(concurrency)
            .collect::<Vec<_>>()
            .await;

        for (idx, files, fallback_domain, tracker_status) in results {
            let t = &mut transfers[idx];
            if let Some(files) = files {
                t.files = files;
            }
            if t.tracker_domain.is_none() {
                if let Some(domain) = fallback_domain {
                    t.tracker_domain = Some(domain);
                }
            }
            if let Some(status) = tracker_status {
                t.tracker_status = Some(status);
            }
        }
        Ok(())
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
        if self.cfg.read_only {
            return Err(MonarrError::Policy(
                "backend is configured read_only; mutation refused".into(),
            ));
        }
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
        if self.cfg.read_only {
            return Err(MonarrError::Policy(
                "backend is configured read_only; mutation refused".into(),
            ));
        }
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
    backends: Arc<RwLock<Vec<Arc<dyn TransferBackend>>>>,
}

impl TransferRouter {
    pub fn new(cfg: ExternalClientsConfig) -> Self {
        Self {
            cfg,
            backends: Arc::new(RwLock::new(Vec::new())),
        }
    }

    pub async fn register_backend(&self, backend: Arc<dyn TransferBackend>) {
        let mut guard = self.backends.write().await;
        if let Some(slot) = guard
            .iter_mut()
            .find(|b| b.kind() == backend.kind() && b.name() == backend.name())
        {
            *slot = backend;
        } else {
            guard.push(backend);
        }
    }

    pub async fn registered_kinds(&self) -> Vec<TransferBackendKind> {
        let guard = self.backends.read().await;
        let mut kinds = Vec::new();
        for b in guard.iter() {
            let k = b.kind();
            if !kinds.contains(&k) {
                kinds.push(k);
            }
        }
        kinds
    }

    pub async fn client_versions(&self) -> Vec<ClientVersionInfo> {
        let backends: Vec<Arc<dyn TransferBackend>> = self.backends.read().await.clone();
        let mut versions = Vec::new();
        for b in backends {
            if let Some(info) = b.client_version().await {
                versions.push(info);
            }
        }
        versions
    }

    pub async fn hydrate_transfers(&self, transfers: &mut [TransferInfo]) -> Result<()> {
        let backends: Vec<Arc<dyn TransferBackend>> = self.backends.read().await.clone();
        for b in backends {
            if let Err(e) = b.hydrate_transfer_details(transfers).await {
                warn!(backend = %b.name(), error = %e, "backend hydrate_transfer_details failed (isolated)");
            }
        }
        Ok(())
    }

    pub async fn reannounce_transfer(&self, info_hash: &str) -> Result<()> {
        let backends: Vec<Arc<dyn TransferBackend>> = self.backends.read().await.clone();
        for b in backends {
            if let Ok(Some(_)) = b.get_transfer(info_hash).await {
                return b.reannounce_transfer(info_hash).await;
            }
        }
        Err(MonarrError::NotFound(format!(
            "transfer '{info_hash}' not found on any active backend"
        )))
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
        let backends: Vec<Arc<dyn TransferBackend>> = self.backends.read().await.clone();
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
        let backends: Vec<Arc<dyn TransferBackend>> = self.backends.read().await.clone();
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
            .iter()
            .find(|b| b.kind() == target_kind)
            .or_else(|| guard.first())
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
        let backends: Vec<Arc<dyn TransferBackend>> = self.backends.read().await.clone();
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
        let backends: Vec<Arc<dyn TransferBackend>> = self.backends.read().await.clone();
        if backends.is_empty() {
            return Err(MonarrError::Transfer {
                backend: "router".into(),
                message: "no transfer backends registered".into(),
            });
        }
        Ok(())
    }
}

/// Bounded exponential-backoff state for automatic unregistered-torrent reannounce retries.
#[derive(Debug, Default)]
pub struct ReannounceTracker {
    attempts: HashMap<String, (u32, DateTime<Utc>)>,
}

impl ReannounceTracker {
    const BACKOFF_SECS: &'static [i64] = &[5, 15, 30, 60, 120];
    const MAX_ATTEMPTS: u32 = 5;

    pub fn should_attempt(
        &mut self,
        info_hash: &str,
        added_at: DateTime<Utc>,
        grace_secs: u64,
        now: DateTime<Utc>,
    ) -> bool {
        if (now - added_at).num_seconds() > grace_secs as i64 {
            self.attempts.remove(info_hash);
            return false;
        }
        match self.attempts.get(info_hash) {
            None => true,
            Some(&(count, _)) if count >= Self::MAX_ATTEMPTS => false,
            Some(&(count, last_at)) => {
                let idx = (count as usize)
                    .saturating_sub(1)
                    .min(Self::BACKOFF_SECS.len() - 1);
                (now - last_at).num_seconds() >= Self::BACKOFF_SECS[idx]
            }
        }
    }

    pub fn record_attempt(&mut self, info_hash: &str, now: DateTime<Utc>) {
        let entry = self
            .attempts
            .entry(info_hash.to_string())
            .or_insert((0, now));
        entry.0 = entry.0.saturating_add(1);
        entry.1 = now;
    }

    pub fn prune_stale(&mut self, now: DateTime<Utc>, grace_secs: u64) {
        let cutoff = (grace_secs as i64).saturating_mul(2).max(60);
        self.attempts
            .retain(|_, (_, last_at)| (now - *last_at).num_seconds() <= cutoff);
    }
}

fn looks_temporarily_unregistered(status: &str) -> bool {
    let s = status.to_ascii_lowercase();
    s.contains("unregistered") || s.contains("not found") || s.contains("not registered")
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

        if !self.router.cfg.auto_reannounce_unregistered {
            cancel.cancelled().await;
            return Ok(());
        }

        let mut tracker = ReannounceTracker::default();
        let mut ticker = tokio::time::interval(Duration::from_secs(15));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = ticker.tick() => {
                    let Ok(mut transfers) = self.router.list_transfers().await else {
                        continue;
                    };
                    let _ = self.router.hydrate_transfers(&mut transfers).await;
                    let now = Utc::now();
                    let grace = self.router.cfg.reannounce_grace_secs;
                    for t in transfers {
                        let Some(ref st) = t.tracker_status else {
                            continue;
                        };
                        if !looks_temporarily_unregistered(st) {
                            continue;
                        }
                        if tracker.should_attempt(&t.info_hash, t.added_at, grace, now) {
                            tracker.record_attempt(&t.info_hash, now);
                            match self.router.reannounce_transfer(&t.info_hash).await {
                                Ok(()) => info!(hash = %t.info_hash, "reannounced newly added unregistered torrent"),
                                Err(MonarrError::Policy(_)) => {}
                                Err(e) => warn!(hash = %t.info_hash, error = %e, "auto-reannounce failed"),
                            }
                        }
                    }
                    tracker.prune_stale(now, grace);
                }
            }
        }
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
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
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
                        "content_path": "/data/downloads/Example.Movie.2024.1080p.mkv",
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
            id: None,
            url: format!("http://{addr}"),
            username: "admin".into(),
            password: SecretString::new("pass"),
            default_category: None,
            read_only: false,
            audit_concurrency: 4,
        })
        .unwrap();

        let list = client.list_transfers().await.unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].backend, TransferBackendKind::Qbittorrent);
        assert_eq!(list[0].tracker_domain.as_deref(), Some("passthepopcorn.me"));
        assert_eq!(list[0].ratio, 2.5);
        assert_eq!(list[0].files.len(), 1);
        assert_eq!(
            list[0].files[0].path,
            PathBuf::from("/data/downloads/Example.Movie.2024.1080p.mkv")
        );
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
            read_only: false,
        })
        .unwrap();

        let list = tr.list_transfers().await.unwrap();
        assert_eq!(list.len(), 1);
        assert!(list[0].is_private);
        assert_eq!(list[0].state, TransferState::Seeding);
    }

    #[tokio::test]
    async fn read_only_qbittorrent_refuses_mutations_without_http_calls() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let app = Router::new().fallback(move || {
            let hits = Arc::clone(&hits_clone);
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                StatusCode::OK
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = QbittorrentBackend::new(QbittorrentConfig {
            id: None,
            url: format!("http://{addr}"),
            username: "admin".into(),
            password: SecretString::new("pass"),
            default_category: None,
            read_only: true,
            audit_concurrency: 4,
        })
        .unwrap();

        let add_err = client
            .add_transfer(AddTransferRequest {
                source: TransferSource::Magnet(
                    "magnet:?xt=urn:btih:0000000000000000000000000000000000000000".into(),
                ),
                save_path: None,
                category: None,
                tags: vec![],
                paused: false,
                skip_hash_check: false,
                preferred_backend: None,
                tracker_hint: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(add_err, MonarrError::Policy(_)));

        let ctrl_err = client
            .control_transfer(
                "0123456789abcdef0123456789abcdef01234567",
                TransferAction::Remove,
                DeletePolicy::ForceDelete,
            )
            .await
            .unwrap_err();
        assert!(matches!(ctrl_err, MonarrError::Policy(_)));

        let tr = TransmissionBackend::new(TransmissionConfig {
            url: format!("http://{addr}/transmission/rpc"),
            username: None,
            password: None,
            read_only: true,
        })
        .unwrap();
        let tr_err = tr
            .control_transfer(
                "aaaa1111bbbb2222cccc3333dddd4444eeee5555",
                TransferAction::Pause,
                DeletePolicy::SafeHardlink,
            )
            .await
            .unwrap_err();
        assert!(matches!(tr_err, MonarrError::Policy(_)));

        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn qbittorrent_reports_live_version_and_buildinfo_and_skips_empty_login() {
        let login_calls = Arc::new(AtomicUsize::new(0));
        let version_calls = Arc::new(AtomicUsize::new(0));
        let login_calls_c = Arc::clone(&login_calls);
        let version_calls_c = Arc::clone(&version_calls);

        let app = Router::new()
            .route(
                "/api/v2/auth/login",
                post(move || {
                    let calls = Arc::clone(&login_calls_c);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        "Ok."
                    }
                }),
            )
            .route(
                "/api/v2/app/version",
                get(move || {
                    let calls = Arc::clone(&version_calls_c);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        "v5.2.3\n"
                    }
                }),
            )
            .route("/api/v2/app/webapiVersion", get(|| async { "2.15.1" }))
            .route(
                "/api/v2/app/buildInfo",
                get(|| async {
                    Json(serde_json::json!({
                        "qt": "6.8.1",
                        "libtorrent": "2.0.14.0",
                        "boost": "1.86.0"
                    }))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = QbittorrentBackend::new(QbittorrentConfig {
            id: None,
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: true,
            audit_concurrency: 4,
        })
        .unwrap();

        let info = client.client_version().await.unwrap();
        assert_eq!(login_calls.load(Ordering::SeqCst), 0);
        assert!(info.reachable);
        assert!(info.read_only);
        assert_eq!(info.client_name, "qBittorrent");
        assert_eq!(info.app_version, "v5.2.3");
        assert_eq!(info.api_version.as_deref(), Some("2.15.1"));
        assert_eq!(info.engine_version.as_deref(), Some("libtorrent 2.0.14.0"));
        assert!(info.error.is_none());

        // Second call within TTL hits version_cache without re-fetching.
        let cached = client.client_version().await.unwrap();
        assert_eq!(cached.app_version, "v5.2.3");
        assert_eq!(version_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn qbittorrent_hydrates_files_with_cache_and_extracts_unregistered_tracker_msg() {
        let files_calls = Arc::new(AtomicUsize::new(0));
        let files_calls_c = Arc::clone(&files_calls);

        let app = Router::new()
            .route(
                "/api/v2/torrents/info",
                get(|| async {
                    Json(serde_json::json!([{
                        "hash": "0123456789abcdef0123456789abcdef01234567",
                        "name": "Example.Movie.2024.1080p",
                        "state": "stalledUP",
                        "save_path": "/downloads/movies",
                        "size": 1000,
                        "downloaded": 1000,
                        "uploaded": 0,
                        "progress": 1.0,
                        "ratio": 0.0,
                        "seeding_time": 3600,
                        "tracker": ""
                    }]))
                }),
            )
            .route(
                "/api/v2/torrents/files",
                get(move || {
                    let calls = Arc::clone(&files_calls_c);
                    async move {
                        calls.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!([{
                            "name": "Example.Movie.2024.1080p/movie.mkv",
                            "size": 1000,
                            "progress": 1.0
                        }]))
                    }
                }),
            )
            .route(
                "/api/v2/torrents/trackers",
                get(|| async {
                    Json(serde_json::json!([
                        { "url": "**[DHT]**", "status": 0, "tier": -1, "msg": "ignored dht" },
                        { "url": "**[PeX]**", "status": 0, "tier": "", "msg": "ignored pex" },
                        { "url": "https://alpha.tracker.org/announce", "status": 2, "tier": 0, "msg": "Working" },
                        { "url": "https://beta.tracker.org/announce", "status": 4, "tier": 1, "msg": "Torrent not registered" }
                    ]))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = QbittorrentBackend::new(QbittorrentConfig {
            id: None,
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: false,
            audit_concurrency: 4,
        })
        .unwrap();

        let mut transfers = client.list_transfers().await.unwrap();
        assert!(transfers[0].tracker_domain.is_none());
        client
            .hydrate_transfer_details(&mut transfers)
            .await
            .unwrap();

        assert_eq!(transfers[0].files.len(), 1);
        assert_eq!(
            transfers[0].files[0].path,
            PathBuf::from("/downloads/movies/Example.Movie.2024.1080p/movie.mkv")
        );
        assert_eq!(
            transfers[0].tracker_domain.as_deref(),
            Some("alpha.tracker.org")
        );
        assert_eq!(
            transfers[0].tracker_status.as_deref(),
            Some("Torrent not registered")
        );
        assert_eq!(files_calls.load(Ordering::SeqCst), 1);

        // Second hydration reuses file_cache for completed torrent (progress >= 1.0).
        let mut transfers_second = client.list_transfers().await.unwrap();
        client
            .hydrate_transfer_details(&mut transfers_second)
            .await
            .unwrap();
        assert_eq!(transfers_second[0].files.len(), 1);
        assert_eq!(files_calls.load(Ordering::SeqCst), 1);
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
            ..Default::default()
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

    #[tokio::test]
    async fn multi_instance_qbittorrent_aggregates_and_routes_controls() {
        let paused_two = Arc::new(AtomicUsize::new(0));
        let paused_two_c = Arc::clone(&paused_two);

        let app1 = Router::new().route(
            "/api/v2/torrents/info",
            get(|| async {
                Json(serde_json::json!([{
                    "hash": "1111111111111111111111111111111111111111",
                    "name": "Box1.Movie.2024",
                    "state": "uploading",
                    "save_path": "/box1",
                    "size": 100,
                    "downloaded": 100,
                    "uploaded": 200,
                    "progress": 1.0,
                    "ratio": 2.0,
                    "seeding_time": 100,
                    "tracker": "https://one.tracker/announce"
                }]))
            }),
        );
        let app2 = Router::new()
            .route(
                "/api/v2/torrents/info",
                get(|| async {
                    Json(serde_json::json!([{
                        "hash": "2222222222222222222222222222222222222222",
                        "name": "Box2.Show.S01",
                        "state": "uploading",
                        "save_path": "/box2",
                        "size": 200,
                        "downloaded": 200,
                        "uploaded": 400,
                        "progress": 1.0,
                        "ratio": 2.0,
                        "seeding_time": 200,
                        "tracker": "https://two.tracker/announce"
                    }]))
                }),
            )
            .route(
                "/api/v2/torrents/pause",
                post(move || {
                    let c = Arc::clone(&paused_two_c);
                    async move {
                        c.fetch_add(1, Ordering::SeqCst);
                        "Ok."
                    }
                }),
            );

        let l1 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a1 = l1.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(l1, app1).await;
        });

        let l2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let a2 = l2.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(l2, app2).await;
        });

        let router = TransferRouter::new(ExternalClientsConfig::default());
        let qb1 = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("seedbox-1".into()),
            url: format!("http://{a1}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: false,
            audit_concurrency: 2,
        })
        .unwrap();
        let qb2 = QbittorrentBackend::new(QbittorrentConfig {
            id: Some("seedbox-2".into()),
            url: format!("http://{a2}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: false,
            audit_concurrency: 2,
        })
        .unwrap();

        router.register_backend(Arc::new(qb1)).await;
        router.register_backend(Arc::new(qb2)).await;

        let all = router.list_transfers().await.unwrap();
        assert_eq!(all.len(), 2);

        router
            .control_transfer(
                "2222222222222222222222222222222222222222",
                TransferAction::Pause,
                DeletePolicy::SafeHardlink,
            )
            .await
            .unwrap();
        assert_eq!(paused_two.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn qbittorrent_reannounce_hits_endpoint_and_respects_read_only() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_c = Arc::clone(&hits);
        let app = Router::new().route(
            "/api/v2/torrents/reannounce",
            post(move || {
                let c = Arc::clone(&hits_c);
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    "Ok."
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let ro = QbittorrentBackend::new(QbittorrentConfig {
            id: None,
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: true,
            audit_concurrency: 2,
        })
        .unwrap();
        assert!(matches!(
            ro.reannounce_transfer("deadbeef").await,
            Err(MonarrError::Policy(_))
        ));
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        let rw = QbittorrentBackend::new(QbittorrentConfig {
            id: None,
            url: format!("http://{addr}"),
            username: String::new(),
            password: SecretString::new(""),
            default_category: None,
            read_only: false,
            audit_concurrency: 2,
        })
        .unwrap();
        rw.reannounce_transfer("deadbeef").await.unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn reannounce_tracker_enforces_backoff_and_max_attempts() {
        let mut tracker = ReannounceTracker::default();
        let t0 = Utc::now();
        assert!(tracker.should_attempt("h1", t0, 300, t0));
        tracker.record_attempt("h1", t0);

        // Immediately within 5s backoff -> false.
        assert!(!tracker.should_attempt("h1", t0, 300, t0 + chrono::Duration::seconds(2)));
        // At +5s -> true.
        let t1 = t0 + chrono::Duration::seconds(5);
        assert!(tracker.should_attempt("h1", t0, 300, t1));
        tracker.record_attempt("h1", t1);

        // Exhaust remaining attempts (up to MAX_ATTEMPTS = 5).
        let mut cur = t1;
        for step in [15i64, 30, 60] {
            cur += chrono::Duration::seconds(step);
            assert!(tracker.should_attempt("h1", t0, 300, cur));
            tracker.record_attempt("h1", cur);
        }
        // 6th attempt -> capped at MAX_ATTEMPTS.
        assert!(!tracker.should_attempt("h1", t0, 300, cur + chrono::Duration::seconds(130)));
        // Past grace window -> false.
        assert!(!tracker.should_attempt("h2", t0, 300, t0 + chrono::Duration::seconds(301)));
    }
}
