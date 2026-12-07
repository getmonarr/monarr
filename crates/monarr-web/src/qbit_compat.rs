use crate::{check_auth, WebAppState, WebReadCache};
use async_trait::async_trait;
use axum::extract::{Extension, Request as AxumRequest, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::Router;
use monarr_core::config::{MonarrConfig, WebConfig};
use monarr_core::{AddTransferRequest, DeletePolicy, Result, TransferAction, TransferInfo};
use monarr_qbit_compat::{
    QbitBtPrefsPatch, QbitCompatBackend, QbitCompatConfig, QbitRuntimeSettings,
};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::OnceCell;
use tower::ServiceExt;

pub use monarr_qbit_compat::{QbitCategoryDto, QbitCompatBridge, QbitQueueOp};

const MAX_QBIT_ADD_BODY_BYTES: usize = 16 * 1024 * 1024 + 256 * 1024;

/// `WebAppState` + `WebReadCache` adapter backing `monarr_qbit_compat::router` for `monarr-web`.
#[derive(Clone)]
pub(crate) struct MonarrWebQbitBackend {
    state: WebAppState,
    cache: Arc<WebReadCache>,
}

impl MonarrWebQbitBackend {
    pub(crate) fn new(state: WebAppState, cache: Arc<WebReadCache>) -> Self {
        Self { state, cache }
    }
}

fn default_save_path_from_value(cfg_val: &Value) -> String {
    cfg_val
        .pointer("/bt_native/download_dir")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            cfg_val
                .pointer("/storage/download_roots/0")
                .and_then(Value::as_str)
        })
        .unwrap_or("./monarr-data/downloads")
        .to_string()
}

fn configured_download_roots_from_value(cfg_val: &Value) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(arr) = cfg_val
        .pointer("/storage/download_roots")
        .and_then(Value::as_array)
    {
        for r in arr {
            if let Some(s) = r.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                roots.push(PathBuf::from(s));
            }
        }
    }
    if let Some(s) = cfg_val
        .pointer("/bt_native/download_dir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        roots.push(PathBuf::from(s));
    }
    if let Some(s) = cfg_val
        .pointer("/usenet/download_dir")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        roots.push(PathBuf::from(s));
    }
    if roots.is_empty() {
        let def = MonarrConfig::default();
        roots.extend(def.storage.download_roots);
        roots.push(def.bt_native.download_dir);
        roots.push(def.usenet.download_dir);
    }
    roots
}

fn qbit_config_from_web(cfg: &WebConfig) -> QbitCompatConfig {
    let allow_anonymous = cfg
        .auth_token
        .as_ref()
        .is_none_or(|t| t.expose_secret().is_empty());
    QbitCompatConfig {
        accepted_usernames: vec!["admin".to_string(), "monarr".to_string()],
        case_insensitive_username: true,
        password: cfg.auth_token.clone(),
        allow_anonymous,
        cookie_secure: cfg.cookie_secure,
        cookie_path: "/".to_string(),
    }
}

#[async_trait]
impl QbitCompatBackend for MonarrWebQbitBackend {
    async fn check_preauthenticated_request(&self, headers: &HeaderMap) -> bool {
        check_auth(&self.state.cfg, headers)
    }

    async fn runtime_settings(&self) -> Result<QbitRuntimeSettings> {
        let cfg_val = self
            .state
            .control
            .get_redacted_config()
            .await
            .unwrap_or(Value::Null);
        let download_dir = default_save_path_from_value(&cfg_val);
        let download_roots = configured_download_roots_from_value(&cfg_val);
        let listen_port = cfg_val
            .pointer("/bt_native/listen_addr")
            .and_then(Value::as_str)
            .and_then(|a| a.rsplit_once(':'))
            .and_then(|(_, p)| p.parse::<u16>().ok())
            .unwrap_or(6881);
        let max_global_peers = cfg_val
            .pointer("/bt_native/max_global_peers")
            .and_then(Value::as_u64)
            .unwrap_or(200);
        let max_peers_per_torrent = cfg_val
            .pointer("/bt_native/max_peers_per_torrent")
            .and_then(Value::as_u64)
            .unwrap_or(50);
        let dht_enabled = cfg_val
            .pointer("/bt_native/enable_dht_public")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let pex_enabled = cfg_val
            .pointer("/bt_native/enable_pex_public")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let lsd_enabled = cfg_val
            .pointer("/bt_native/enable_lsd_public")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        Ok(QbitRuntimeSettings {
            download_dir,
            download_roots,
            listen_port,
            max_global_peers,
            max_peers_per_torrent,
            dht_enabled,
            pex_enabled,
            lsd_enabled,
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
            self.state
                .control
                .patch_config(json!({ "bt_native": Value::Object(bt_patch) }))
                .await?;
        }
        Ok(())
    }

    async fn list_transfers_cached(&self) -> Result<Arc<Vec<TransferInfo>>> {
        self.cache.get_transfers(&self.state).await
    }

    async fn invalidate_transfers_cache(&self) {
        self.cache.invalidate_transfers().await;
    }

    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
        self.state.control.add_transfer(req).await
    }

    async fn control_transfer(
        &self,
        info_hash: &str,
        action: TransferAction,
        delete_policy: DeletePolicy,
    ) -> Result<()> {
        self.state
            .control
            .control_transfer(info_hash, action, delete_policy)
            .await
    }

    async fn inspect_transfer(&self, info_hash: &str) -> Result<Value> {
        self.state.control.inspect_transfer(info_hash).await
    }

    async fn tune_transfer(&self, info_hash: &str, patch: Value) -> Result<Value> {
        self.state.control.tune_transfer(info_hash, patch).await
    }

    async fn set_transfer_location(&self, info_hash: &str, path: &str) -> Result<Value> {
        self.state
            .control
            .set_transfer_location(info_hash, path)
            .await
    }

    async fn set_transfer_file_priority(
        &self,
        info_hash: &str,
        file_ids: Vec<usize>,
        priority: u8,
    ) -> Result<Value> {
        self.state
            .control
            .set_transfer_file_priority(info_hash, file_ids, priority)
            .await
    }

    async fn edit_transfer_trackers(&self, info_hash: &str, req: Value) -> Result<Value> {
        self.state
            .control
            .edit_transfer_trackers(info_hash, req)
            .await
    }

    async fn ban_transfer_peers(&self, peers: Vec<String>) -> Result<Value> {
        self.state.control.ban_transfer_peers(peers).await
    }

    async fn transfer_global_limits(&self, update: Option<Value>) -> Result<Value> {
        self.state.control.transfer_global_limits(update).await
    }

    async fn bt_native_telemetry(&self) -> Result<Value> {
        self.state.control.bt_native_telemetry().await
    }

    async fn bt_queue_prefs_get(&self) -> Result<Value> {
        self.state.control.bt_queue_prefs_get().await
    }

    async fn bt_queue_prefs_save(&self, prefs: Value) -> Result<Value> {
        self.state.control.bt_queue_prefs_save(prefs).await
    }
}

async fn dispatch_qbit(
    State(st): State<WebAppState>,
    Extension(inner_cell): Extension<Arc<OnceCell<Router>>>,
    Extension(bridge_holder): Extension<Arc<Option<Arc<dyn QbitCompatBridge>>>>,
    cache_opt: Option<Extension<Arc<WebReadCache>>>,
    req: AxumRequest,
) -> Response {
    let inner = inner_cell
        .get_or_init(|| async {
            let cache = cache_opt
                .map(|Extension(c)| c)
                .unwrap_or_else(|| Arc::new(WebReadCache::new()));
            let backend = Arc::new(MonarrWebQbitBackend::new(st.clone(), cache));
            let cfg = qbit_config_from_web(&st.cfg);
            monarr_qbit_compat::router(
                backend,
                cfg,
                (*bridge_holder).clone(),
                MAX_QBIT_ADD_BODY_BYTES,
            )
        })
        .await
        .clone();
    inner.oneshot(req).await.into_response()
}

/// Build the qBittorrent WebAPI v2 router without a runtime bridge.
pub fn router() -> Router<WebAppState> {
    router_with_bridge(None)
}

/// Build the qBittorrent WebAPI v2 router with an optional Stage 3 runtime bridge.
pub fn router_with_bridge(bridge: Option<Arc<dyn QbitCompatBridge>>) -> Router<WebAppState> {
    let inner_cell: Arc<OnceCell<Router>> = Arc::new(OnceCell::new());
    let bridge_holder = Arc::new(bridge);
    Router::new()
        .fallback(dispatch_qbit)
        .layer(Extension(inner_cell))
        .layer(Extension(bridge_holder))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EventBus;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{header, Request, StatusCode};
    use chrono::Utc;
    use monarr_core::{
        ModuleDescriptor, ModuleId, MonarrError, SecretString, TransferBackendKind,
        TransferContentLayout, TransferFile, TransferFilePriority, TransferState,
    };
    use monarr_kernel::control::ControlPlane;
    use std::net::SocketAddr;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use tower::ServiceExt;

    struct MockQbitControl {
        root_dir: PathBuf,
        transfers: Mutex<Vec<TransferInfo>>,
        last_add: Mutex<Option<AddTransferRequest>>,
        last_delete: Mutex<Option<(String, DeletePolicy)>>,
        last_location: Mutex<Option<(String, String)>>,
        last_file_prio: Mutex<Option<(String, Vec<usize>, u8)>>,
        last_config_patch: Mutex<Option<Value>>,
        tunes: Mutex<Vec<(String, Value)>>,
        global_limits: Mutex<Value>,
        queue_prefs: Mutex<Value>,
        telemetry: Mutex<Option<Value>>,
        seq_dl: AtomicBool,
        fail_patch_config: AtomicBool,
        fail_global_limits: AtomicBool,
        fail_tune_transfer: AtomicBool,
    }

    impl MockQbitControl {
        fn new(root_dir: PathBuf) -> Self {
            let hash = "0123456789abcdef0123456789abcdef01234567".to_string();
            Self {
                transfers: Mutex::new(vec![TransferInfo {
                    id: hash.clone(),
                    info_hash: hash,
                    name: "Show.S01E01".to_string(),
                    backend: TransferBackendKind::NativeBt,
                    state: TransferState::Seeding,
                    is_private: true,
                    tracker_domain: Some("tracker.example.org".to_string()),
                    tracker_status: Some("working".to_string()),
                    category: Some("tv".to_string()),
                    tags: vec!["hd".to_string()],
                    save_path: root_dir.join("tv"),
                    total_bytes: 1_000_000,
                    downloaded_bytes: 1_000_000,
                    uploaded_bytes: 2_500_000,
                    download_rate_bps: 0,
                    upload_rate_bps: 50_000,
                    progress: 1.0,
                    ratio: 2.5,
                    seed_time_secs: 3600,
                    added_at: Utc::now(),
                    completed_at: Some(Utc::now()),
                    files: vec![TransferFile {
                        path: root_dir.join("tv/Show.S01E01.mkv"),
                        size_bytes: 1_000_000,
                        progress: 1.0,
                        priority: TransferFilePriority::Normal,
                        ..Default::default()
                    }],
                    last_activity_at: Some(Utc::now()),
                    ratio_limit: Some(2.0),
                    seeding_time_limit_mins: Some(1440),
                    inactive_seeding_time_limit_mins: Some(-1),
                    client_state: Some("uploading".to_string()),
                }]),
                root_dir,
                last_add: Mutex::new(None),
                last_delete: Mutex::new(None),
                last_location: Mutex::new(None),
                last_file_prio: Mutex::new(None),
                last_config_patch: Mutex::new(None),
                tunes: Mutex::new(Vec::new()),
                global_limits: Mutex::new(json!({
                    "download_limit_bps": 102400,
                    "upload_limit_bps": 51200,
                    "alt_speed_enabled": false,
                })),
                queue_prefs: Mutex::new(json!({
                    "queueing_enabled": false,
                    "max_active_downloads": 7,
                    "max_active_uploads": 9,
                    "max_active_torrents": 12,
                    "dont_count_slow_torrents": true,
                    "slow_torrent_dl_rate_threshold_kib": 10,
                    "slow_torrent_ul_rate_threshold_kib": 15,
                    "slow_torrent_inactive_timer_secs": 120,
                    "max_ratio_enabled": true,
                    "max_ratio": 2.5,
                    "max_seeding_time_enabled": true,
                    "max_seeding_time": 4320,
                    "max_inactive_seeding_time_enabled": false,
                    "max_inactive_seeding_time": -1,
                    "auto_tmm_enabled": true,
                    "torrent_content_layout": "subfolder",
                    "alt_dl_limit_bps": 10000,
                    "alt_up_limit_bps": 5000,
                })),
                telemetry: Mutex::new(None),
                seq_dl: AtomicBool::new(false),
                fail_patch_config: AtomicBool::new(false),
                fail_global_limits: AtomicBool::new(false),
                fail_tune_transfer: AtomicBool::new(false),
            }
        }
    }

    #[async_trait]
    impl ControlPlane for MockQbitControl {
        async fn require_module_enabled(&self, _id: ModuleId) -> Result<()> {
            Ok(())
        }
        async fn require_any_module_enabled(&self, _ids: &[ModuleId]) -> Result<()> {
            Ok(())
        }
        async fn status_json(&self) -> Result<Value> {
            Ok(json!({ "ok": true }))
        }
        async fn list_modules(&self) -> Vec<ModuleDescriptor> {
            vec![]
        }
        async fn toggle_module(&self, _id: ModuleId, _enabled: bool) -> Result<ModuleDescriptor> {
            Err(MonarrError::Policy("unused".into()))
        }
        async fn get_redacted_config(&self) -> Result<Value> {
            Ok(json!({
                "storage": { "download_roots": [self.root_dir] },
                "bt_native": {
                    "download_dir": self.root_dir,
                    "enable_dht_public": false,
                    "max_peers_per_torrent": 80,
                    "max_global_peers": 350,
                },
            }))
        }
        async fn patch_config(&self, patch: Value) -> Result<Value> {
            if self.fail_patch_config.load(Ordering::SeqCst) {
                return Err(MonarrError::Policy("config mutations locked".into()));
            }
            *self.last_config_patch.lock().unwrap() = Some(patch);
            Ok(json!({ "ok": true }))
        }
        async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
            Ok(self.transfers.lock().unwrap().clone())
        }
        async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
            *self.last_add.lock().unwrap() = Some(req);
            Ok(self.transfers.lock().unwrap()[0].clone())
        }
        async fn control_transfer(
            &self,
            info_hash: &str,
            action: TransferAction,
            policy: DeletePolicy,
        ) -> Result<()> {
            if action == TransferAction::Remove {
                *self.last_delete.lock().unwrap() = Some((info_hash.to_string(), policy));
                self.transfers
                    .lock()
                    .unwrap()
                    .retain(|t| t.info_hash != info_hash);
            }
            Ok(())
        }
        async fn inspect_transfer(&self, info_hash: &str) -> Result<Value> {
            let list = self.transfers.lock().unwrap();
            let t = list
                .iter()
                .find(|t| t.info_hash.eq_ignore_ascii_case(info_hash))
                .ok_or_else(|| MonarrError::NotFound("not found".into()))?;
            Ok(json!({
                "info": t,
                "trackers": [{
                    "url": "https://tracker.example.org/announce?passkey=secret",
                    "status": "working",
                    "num_seeds": 14,
                    "num_leeches": 3,
                    "num_peers": 17,
                }],
                "peers": [
                    { "ip": "10.0.0.2", "port": 51413, "client": "qBittorrent/5.0", "progress": 1.0 },
                    { "ip": "10.0.0.3", "port": 51414, "client": "Monarr/0.1", "progress": 0.45 },
                ],
                "download_limit_bps": 250_000,
                "upload_limit_bps": 125_000,
                "queue_position": 4,
                "auto_tmm": true,
                "force_start": true,
                "super_seeding": false,
                "sequential_download": self.seq_dl.load(Ordering::SeqCst),
                "first_last_piece_prio": true,
            }))
        }
        async fn tune_transfer(&self, info_hash: &str, patch: Value) -> Result<Value> {
            if self.fail_tune_transfer.load(Ordering::SeqCst) {
                return Err(MonarrError::Policy("tune rejected".into()));
            }
            if let Some(b) = patch.get("sequential_download").and_then(Value::as_bool) {
                self.seq_dl.store(b, Ordering::SeqCst);
            }
            self.tunes
                .lock()
                .unwrap()
                .push((info_hash.to_string(), patch));
            Ok(json!({ "ok": true }))
        }
        async fn set_transfer_location(&self, info_hash: &str, path: &str) -> Result<Value> {
            *self.last_location.lock().unwrap() = Some((info_hash.to_string(), path.to_string()));
            Ok(json!({ "ok": true }))
        }
        async fn set_transfer_file_priority(
            &self,
            info_hash: &str,
            file_ids: Vec<usize>,
            priority: u8,
        ) -> Result<Value> {
            *self.last_file_prio.lock().unwrap() =
                Some((info_hash.to_string(), file_ids, priority));
            Ok(json!({ "ok": true }))
        }
        async fn transfer_global_limits(&self, update: Option<Value>) -> Result<Value> {
            if let Some(u) = update {
                if self.fail_global_limits.load(Ordering::SeqCst) {
                    return Err(MonarrError::Policy("limit update failed".into()));
                }
                let mut g = self.global_limits.lock().unwrap();
                if let Some(dl) = u.get("download_limit_bps") {
                    g["download_limit_bps"] = dl.clone();
                }
                if let Some(ul) = u.get("upload_limit_bps") {
                    g["upload_limit_bps"] = ul.clone();
                }
                if let Some(alt) = u.get("alt_speed_enabled") {
                    g["alt_speed_enabled"] = alt.clone();
                }
            }
            Ok(self.global_limits.lock().unwrap().clone())
        }
        async fn bt_queue_prefs_get(&self) -> Result<Value> {
            Ok(self.queue_prefs.lock().unwrap().clone())
        }
        async fn bt_queue_prefs_save(&self, prefs: Value) -> Result<Value> {
            *self.queue_prefs.lock().unwrap() = prefs.clone();
            Ok(prefs)
        }
        async fn bt_native_telemetry(&self) -> Result<Value> {
            if let Some(v) = self.telemetry.lock().unwrap().clone() {
                Ok(v)
            } else {
                Err(MonarrError::ModuleDisabled(ModuleId::BtNative))
            }
        }
    }

    type RenameLog = Arc<Mutex<Vec<(String, String, String, bool)>>>;

    struct MockQbitBridge {
        reannounced: Arc<Mutex<Vec<String>>>,
        renamed: RenameLog,
        cats: Mutex<Vec<QbitCategoryDto>>,
        tags: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl QbitCompatBridge for MockQbitBridge {
        async fn export_torrent(&self, _info_hash: &str) -> Result<Vec<u8>> {
            Ok(b"d4:infod4:name4:teste4:testi1ee".to_vec())
        }
        async fn reannounce_transfer(&self, info_hash: &str) -> Result<()> {
            self.reannounced.lock().unwrap().push(info_hash.to_string());
            Ok(())
        }
        async fn piece_states(&self, _info_hash: &str) -> Result<Vec<u8>> {
            Ok(vec![2, 1, 0])
        }
        async fn list_categories(&self) -> Result<Vec<QbitCategoryDto>> {
            Ok(self.cats.lock().unwrap().clone())
        }
        async fn upsert_category(&self, category: QbitCategoryDto) -> Result<()> {
            let mut guard = self.cats.lock().unwrap();
            guard.retain(|c| c.name != category.name);
            guard.push(category);
            Ok(())
        }
        async fn remove_categories(&self, names: Vec<String>) -> Result<()> {
            self.cats
                .lock()
                .unwrap()
                .retain(|c| !names.contains(&c.name));
            Ok(())
        }
        async fn list_tags(&self) -> Result<Vec<String>> {
            Ok(self.tags.lock().unwrap().clone())
        }
        async fn create_tags(&self, tags: Vec<String>) -> Result<()> {
            let mut guard = self.tags.lock().unwrap();
            for t in tags {
                if !guard.contains(&t) {
                    guard.push(t);
                }
            }
            Ok(())
        }
        async fn delete_tags(&self, tags: Vec<String>) -> Result<()> {
            self.tags.lock().unwrap().retain(|t| !tags.contains(t));
            Ok(())
        }
        async fn set_queue_priority(&self, _hashes: Vec<String>, _op: QbitQueueOp) -> Result<()> {
            Ok(())
        }
        async fn rename_file(&self, info_hash: &str, old_path: &str, new_path: &str) -> Result<()> {
            self.renamed.lock().unwrap().push((
                info_hash.to_string(),
                old_path.to_string(),
                new_path.to_string(),
                false,
            ));
            Ok(())
        }
        async fn rename_folder(
            &self,
            info_hash: &str,
            old_path: &str,
            new_path: &str,
        ) -> Result<()> {
            self.renamed.lock().unwrap().push((
                info_hash.to_string(),
                old_path.to_string(),
                new_path.to_string(),
                true,
            ));
            Ok(())
        }
    }

    fn build_test_app(
        ctrl: Arc<MockQbitControl>,
        bridge: Option<Arc<dyn QbitCompatBridge>>,
    ) -> Router {
        let state = WebAppState {
            cfg: WebConfig {
                auth_token: Some(SecretString::new("secret-pw")),
                enable_qbit_compat: true,
                ..Default::default()
            },
            control: ctrl,
            mcp: None,
            events: EventBus::default(),
        };
        router_with_bridge(bridge)
            .layer(Extension(Arc::new(WebReadCache::new())))
            .with_state(state)
    }

    #[tokio::test]
    async fn qbit_compat_full_v5_api_and_delta_sync_and_safety_gates() {
        let base = std::env::temp_dir().join(format!("monarr-qbit-api-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let ctrl = Arc::new(MockQbitControl::new(base.clone()));
        let reannounced = Arc::new(Mutex::new(Vec::new()));
        let renamed = Arc::new(Mutex::new(Vec::new()));
        let bridge = Arc::new(MockQbitBridge {
            reannounced: Arc::clone(&reannounced),
            renamed: Arc::clone(&renamed),
            cats: Mutex::new(Vec::new()),
            tags: Mutex::new(Vec::new()),
        });
        let app = build_test_app(Arc::clone(&ctrl), Some(bridge));

        let login_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/auth/login")
                    .body(Body::from("username=admin&password=secret-pw"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(login_res.status(), StatusCode::OK);
        let set_cookie = login_res
            .headers()
            .get(header::SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let sid_cookie = set_cookie.split(';').next().unwrap().to_string();

        let webapi = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/app/webapiVersion")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(webapi.status(), StatusCode::OK);
        let webapi_bytes = axum::body::to_bytes(webapi.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(&webapi_bytes[..], b"2.11.2");

        let md0 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/sync/maindata?rid=0")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let md0_json: Value =
            serde_json::from_slice(&axum::body::to_bytes(md0.into_body(), 64_000).await.unwrap())
                .unwrap();
        assert_eq!(md0_json["full_update"], true);
        let rid1 = md0_json["rid"].as_u64().unwrap();
        assert!(md0_json["torrents"]["0123456789abcdef0123456789abcdef01234567"].is_object());

        let md1 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v2/sync/maindata?rid={rid1}"))
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let md1_json: Value =
            serde_json::from_slice(&axum::body::to_bytes(md1.into_body(), 64_000).await.unwrap())
                .unwrap();
        assert_eq!(md1_json["full_update"], false);
        assert!(md1_json.get("torrents").is_none());

        let add_body = url::form_urlencoded::Serializer::new(String::new())
            .append_pair(
                "urls",
                "magnet:?xt=urn:btih:abcdef0123456789abcdef0123456789abcdef01",
            )
            .append_pair("stopped", "true")
            .append_pair("autoTMM", "true")
            .append_pair("contentLayout", "Subfolder")
            .append_pair("ratioLimit", "1.5")
            .append_pair("seedingTimeLimit", "720")
            .append_pair("sequentialDownload", "true")
            .finish();
        let add_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/add")
                    .header(header::COOKIE, &sid_cookie)
                    .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(Body::from(add_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(add_res.status(), StatusCode::OK);
        let added = ctrl.last_add.lock().unwrap().take().unwrap();
        assert!(added.paused);
        assert_eq!(added.auto_tmm, Some(true));
        assert_eq!(added.content_layout, Some(TransferContentLayout::Subfolder));
        assert_eq!(added.ratio_limit, Some(1.5));
        assert_eq!(added.seeding_time_limit_mins, Some(720));
        assert!(ctrl.seq_dl.load(Ordering::SeqCst));

        let prio_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/filePrio")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::from(
                        "hash=0123456789abcdef0123456789abcdef01234567&id=0|1&priority=0",
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(prio_res.status(), StatusCode::OK);
        assert_eq!(ctrl.last_file_prio.lock().unwrap().as_ref().unwrap().2, 0);

        let states_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/torrents/pieceStates?hash=0123456789abcdef0123456789abcdef01234567")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(states_res.status(), StatusCode::OK);
        let states_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(states_res.into_body(), 1024)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(states_json, json!([2, 1, 0]));

        let export_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/torrents/export?hash=0123456789abcdef0123456789abcdef01234567")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(export_res.status(), StatusCode::OK);
        assert_eq!(
            axum::body::to_bytes(export_res.into_body(), 1024)
                .await
                .unwrap(),
            &b"d4:infod4:name4:teste4:testi1ee"[..]
        );

        let reann_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/reannounce")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::from(
                        "hashes=0123456789abcdef0123456789abcdef01234567",
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(reann_res.status(), StatusCode::OK);
        assert_eq!(reannounced.lock().unwrap().len(), 1);

        let ren_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/renameFile")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::from(
                        "hash=0123456789abcdef0123456789abcdef01234567&oldPath=a.mkv&newPath=b.mkv",
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ren_res.status(), StatusCode::OK);
        assert_eq!(renamed.lock().unwrap().len(), 1);

        let seq_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/toggleSequentialDownload")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::from("hashes=all"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(seq_res.status(), StatusCode::OK);
        assert!(!ctrl.seq_dl.load(Ordering::SeqCst));

        let share_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/setShareLimits")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::from(
                        "hashes=all&ratioLimit=2.5&seedingTimeLimit=1440&inactiveSeedingTimeLimit=60",
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(share_res.status(), StatusCode::OK);

        let bad_loc = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/setLocation")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::from("hashes=all&location=/etc/escape"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(bad_loc.status(), StatusCode::BAD_REQUEST);

        let good_loc = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/setLocation")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::from("hashes=all&location=moved"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(good_loc.status(), StatusCode::OK);
        assert!(ctrl.last_location.lock().unwrap().is_some());

        let cat_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/createCategory")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::from("category=anime&savePath=anime"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(cat_res.status(), StatusCode::OK);
        let cats_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/torrents/categories")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let cats_json: Value = serde_json::from_slice(
            &axum::body::to_bytes(cats_res.into_body(), 4096)
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(cats_json["anime"]["savePath"].is_string());

        let del_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/torrents/delete")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::from("hashes=all&deleteFiles=true"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(del_res.status(), StatusCode::OK);
        assert_eq!(
            ctrl.last_delete.lock().unwrap().as_ref().unwrap().1,
            DeletePolicy::SafeHardlink
        );

        let rid2 = md1_json["rid"].as_u64().unwrap();
        let md2 = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v2/sync/maindata?rid={rid2}"))
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let md2_json: Value =
            serde_json::from_slice(&axum::body::to_bytes(md2.into_body(), 64_000).await.unwrap())
                .unwrap();
        assert_eq!(
            md2_json["torrents_removed"],
            json!(["0123456789abcdef0123456789abcdef01234567"])
        );

        let logout_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/auth/logout")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(logout_res.status(), StatusCode::OK);
        let post_logout = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/api/v2/app/version")
                    .header(header::COOKIE, &sid_cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(post_logout.status(), StatusCode::FORBIDDEN);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn qbit_compat_adapter_ssrf_btn_and_preferences_pointer_contract() {
        let base = std::env::temp_dir().join(format!("monarr-qbit-web-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let ctrl = Arc::new(MockQbitControl::new(base.clone()));
        let app = build_test_app(Arc::clone(&ctrl), None);

        for blocked_url in [
            "http://169.254.169.254/latest/meta-data/",
            "http://127.0.0.1:9999/secret.torrent",
            "https://broadcasthe.net/torrents.php?action=download&id=42",
        ] {
            let body = url::form_urlencoded::Serializer::new(String::new())
                .append_pair("urls", blocked_url)
                .finish();
            let res = app
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/api/v2/torrents/add")
                        .header(header::AUTHORIZATION, "Bearer secret-pw")
                        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
                        .body(Body::from(body))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::FORBIDDEN);
            assert!(ctrl.last_add.lock().unwrap().is_none());
        }

        // setPreferences maps max_connec_per_torrent -> bt_native.max_peers_per_torrent in MonarrConfig.
        let clamp_res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/app/setPreferences")
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .body(Body::from(r#"{"max_connec_per_torrent": 99999}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(clamp_res.status(), StatusCode::OK);
        let cfg_patch = ctrl.last_config_patch.lock().unwrap().take().unwrap();
        assert_eq!(cfg_patch["bt_native"]["max_peers_per_torrent"], 500);

        ctrl.fail_patch_config.store(true, Ordering::SeqCst);
        let fail_pref = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/v2/app/setPreferences")
                    .header(header::AUTHORIZATION, "Bearer secret-pw")
                    .body(Body::from(r#"{"dht": true, "should_not_persist": "nope"}"#))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(fail_pref.status(), StatusCode::FORBIDDEN);
        ctrl.fail_patch_config.store(false, Ordering::SeqCst);

        // Cross-origin CSRF on login blocked + 5-failure lockout.
        let mut csrf_login = Request::builder()
            .method("POST")
            .uri("/api/v2/auth/login")
            .header(header::HOST, "nas.local:8787")
            .header(header::ORIGIN, "http://evil.example")
            .body(Body::from("username=admin&password=secret-pw"))
            .unwrap();
        csrf_login
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([198, 51, 100, 10], 4321))));
        let csrf_res = app.clone().oneshot(csrf_login).await.unwrap();
        assert_eq!(csrf_res.status(), StatusCode::FORBIDDEN);

        let _ = std::fs::remove_dir_all(&base);
    }
}
