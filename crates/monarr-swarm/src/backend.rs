//! `MonarrSwarmBackend`: isolated `TransferBackend` enforcing the 4 Hard BTN/PTP
//! Isolation Walls for Monarr Mycelium.
//!
//! Wall 1 — Routing Interlock:
//!   Accepts `monarr-swarm+https://` manifest URIs and `private=1` + `MONARR-SWARM:`
//!   `.torrent` payloads only. Immutably refuses `broadcasthe.net`, `landof.tv`,
//!   `passthepopcorn.me`, and all strict-whitelist tracker domains fail-closed before
//!   touching `monarr-bt`.
//!
//! Wall 2 — Process / DB / Network Quarantine:
//!   Dedicated `swarm-data/{swarm.db, swarm_catalog.db, seeds/, torrents/, keys/}`
//!   (`0o700` dir on Unix), dedicated listen port, optional independent `bind_interface`
//!   and `proxy_url`, never passed `monarr.db`, and excluded from `TransferRouter`
//!   BTN/PTP egress audits (`audit_fleet_egress_ips_with_transfers`).
//!
//! Wall 3 — Cryptographically Distinct Infohashes:
//!   Rejects non-`private=1` torrents and any `.torrent` whose `info.source` does not
//!   start with `"MONARR-SWARM:"` (with a non-empty short ID).
//!
//! Wall 4 — Hardlink CoW Safety Boundary:
//!   Exposes [`open_seed_nofollow`] (`O_NOFOLLOW`, rejecting `..`, NUL, and symlinks)
//!   as the single seed-file access boundary for `swarm-data/seeds/`. Phase 4 plugs
//!   in `monarr-bt`'s `break_hardlink_cow()` before any cross-seed piece rewrite.

use crate::db::{ensure_dir_0700, set_permissions_mode, SwarmCatalogDb, SwarmDb};
use async_trait::async_trait;
use chrono::Utc;
use monarr_bt::config::{BtNativeConfig, PrivateTrackerMode};
use monarr_bt::policy::check_tracker_url_policy;
use monarr_core::{
    is_immutable_btn_tracker_domain, is_immutable_ptp_tracker_domain,
    is_strict_whitelist_tracker_domain, AddTransferRequest, ClientVersionInfo, DeletePolicy,
    MonarrError, Result, TransferAction, TransferBackend, TransferBackendKind, TransferInfo,
    TransferSource, TransferState,
};
use monarr_metainfo::metainfo::TorrentMetainfo;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use tokio::sync::RwLock;

/// Canonical URI scheme reserved exclusively for Monarr Mycelium manifests.
pub const SWARM_MANIFEST_SCHEME: &str = "monarr-swarm+https://";
/// Required `info.source` prefix enforcing distinct swarm infohashes (Wall 3).
pub const SWARM_INFO_SOURCE_PREFIX: &str = "MONARR-SWARM:";
/// Default dedicated listen address for `SwarmNoise` (distinct from `6881`).
pub const DEFAULT_SWARM_LISTEN_ADDR: &str = "0.0.0.0:51820";
/// Default graceful shutdown drain timeout for `ModuleId::Swarm`.
pub const DEFAULT_SWARM_SHUTDOWN_DRAIN_SECS: u64 = 8;

/// Runtime configuration for `ModuleId::Swarm` (all safe, isolated defaults).
#[derive(Debug, Clone)]
pub struct SwarmConfig {
    pub enabled: bool,
    pub data_dir: PathBuf,
    pub listen_addr: String,
    pub bind_interface: Option<String>,
    pub proxy_url: Option<String>,
    pub auto_ingest: bool,
    pub catalog_cache_max_bytes: usize,
}

impl Default for SwarmConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            data_dir: PathBuf::from("./swarm-data"),
            listen_addr: DEFAULT_SWARM_LISTEN_ADDR.to_string(),
            bind_interface: None,
            proxy_url: None,
            auto_ingest: false,
            catalog_cache_max_bytes: crate::db::DEFAULT_TORRENT_CACHE_MAX_BYTES,
        }
    }
}

/// Isolated on-disk directory layout under `swarm-data/` (Wall 2).
#[derive(Debug, Clone)]
pub struct SwarmPaths {
    root: PathBuf,
}

impl SwarmPaths {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn swarm_db_path(&self) -> PathBuf {
        self.root.join("swarm.db")
    }

    pub fn catalog_db_path(&self) -> PathBuf {
        self.root.join("swarm_catalog.db")
    }

    pub fn seeds_dir(&self) -> PathBuf {
        self.root.join("seeds")
    }

    pub fn torrents_dir(&self) -> PathBuf {
        self.root.join("torrents")
    }

    pub fn keys_dir(&self) -> PathBuf {
        self.root.join("keys")
    }

    /// Create all isolated `swarm-data/` subdirectories with `0o700` permissions on Unix.
    pub fn ensure_dirs_0700(&self) -> Result<()> {
        ensure_dir_0700(&self.root)?;
        ensure_dir_0700(&self.seeds_dir())?;
        ensure_dir_0700(&self.torrents_dir())?;
        ensure_dir_0700(&self.keys_dir())?;
        Ok(())
    }
}

/// Build an always-strict `monarr-bt` config scoped strictly to `swarm-data/`.
///
/// Explicitly overrides upstream `enable_dht_public = true` / `enable_pex_public = true`
/// defaults to `false` and locks `approved_private_trackers` empty so BTN/PTP domains
/// cannot be contacted under any setting.
pub fn strict_swarm_bt_config(paths: &SwarmPaths, cfg: &SwarmConfig) -> BtNativeConfig {
    BtNativeConfig {
        listen_addr: cfg.listen_addr.clone(),
        download_dir: paths.seeds_dir(),
        resume_dir: paths.torrents_dir(),
        private_tracker_mode: PrivateTrackerMode::AlwaysStrict,
        enable_dht_public: false,
        enable_pex_public: false,
        enable_lsd_public: false,
        enable_webseeds_public: false,
        require_private_torrents: true,
        use_default_strict_whitelist: true,
        acknowledge_strict_whitelist_override: false,
        approved_private_trackers: Vec::new(),
        bind_interface: cfg.bind_interface.clone(),
        proxy_url: cfg.proxy_url.clone(),
        ssrf_mitigation: true,
        enable_port_mapping: false,
        ..BtNativeConfig::default()
    }
}

/// Returns `true` when `raw` starts with `monarr-swarm+https://` (ASCII case-insensitive).
pub fn is_swarm_manifest_uri(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.len() >= SWARM_MANIFEST_SCHEME.len()
        && trimmed[..SWARM_MANIFEST_SCHEME.len()].eq_ignore_ascii_case(SWARM_MANIFEST_SCHEME)
}

fn decode_percent_host(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            let b = ((hi << 4) | lo) as u8;
            if b.is_ascii_control()
                || b.is_ascii_whitespace()
                || matches!(b, b'%' | b'/' | b'\\' | b'?' | b'#' | b'@')
            {
                return None;
            }
            out.push(b);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn extract_host_strict(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    let authority = if let Some((_scheme, rest)) = trimmed.split_once("://") {
        rest.split(['/', '\\', '?', '#']).next().unwrap_or("")
    } else {
        let stripped = trimmed.strip_prefix("//").unwrap_or(trimmed);
        stripped.split(['/', '\\', '?', '#']).next().unwrap_or("")
    };
    let host_port = authority.rsplit('@').next().unwrap_or(authority).trim();
    if host_port.is_empty() || host_port.contains('\\') {
        return None;
    }
    let decoded = if host_port.contains('%') {
        decode_percent_host(host_port)?
    } else {
        host_port.to_string()
    };
    if decoded.contains('%')
        || decoded.contains('\\')
        || decoded.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    let parsed = url::Url::parse(&format!("http://{decoded}/")).ok()?;
    if !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.path() != "/"
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        return None;
    }
    let host = parsed
        .host_str()?
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    (!host.is_empty() && !host.contains('%')).then_some(host)
}

fn reject_forbidden_tracker_host(host: &str, context: &str) -> Result<()> {
    if is_immutable_btn_tracker_domain(host) {
        return Err(MonarrError::Policy(format!(
            "MonarrSwarm Wall 1 blocked BTN tracker domain '{host}' in {context}; route strictly to external whitelisted BT client"
        )));
    }
    if is_immutable_ptp_tracker_domain(host) {
        return Err(MonarrError::Policy(format!(
            "MonarrSwarm Wall 1 blocked PTP tracker domain '{host}' in {context}; route strictly to external whitelisted BT client"
        )));
    }
    if is_strict_whitelist_tracker_domain(host) {
        return Err(MonarrError::Policy(format!(
            "MonarrSwarm Wall 1 blocked strict-whitelist tracker domain '{host}' in {context}; route strictly to external whitelisted BT client"
        )));
    }
    Ok(())
}

fn reject_forbidden_url(raw_url: &str, bt_cfg: &BtNativeConfig, context: &str) -> Result<()> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let host = extract_host_strict(trimmed).ok_or_else(|| {
        MonarrError::Policy(format!(
            "MonarrSwarm Wall 1 rejected malformed URL in {context}"
        ))
    })?;
    reject_forbidden_tracker_host(&host, context)?;
    if !is_swarm_manifest_uri(trimmed) {
        check_tracker_url_policy(trimmed, bt_cfg)?;
    }
    Ok(())
}

/// Validate a `.torrent` payload against MonarrSwarm Walls 1 and 3.
pub fn validate_swarm_metainfo(raw: &[u8], bt_cfg: &BtNativeConfig) -> Result<TorrentMetainfo> {
    let meta = TorrentMetainfo::from_bytes(raw)?;
    if !meta.is_private {
        return Err(MonarrError::Policy(format!(
            "MonarrSwarm Wall 3 rejected non-private torrent '{}': private=1 is mandatory",
            meta.info_hash_v1_hex
        )));
    }
    let Some(source) = meta.source.as_deref() else {
        return Err(MonarrError::Policy(format!(
            "MonarrSwarm Wall 3 rejected torrent '{}' missing info.source '{SWARM_INFO_SOURCE_PREFIX}<short_id>'",
            meta.info_hash_v1_hex
        )));
    };
    let Some(short_id) = source.strip_prefix(SWARM_INFO_SOURCE_PREFIX) else {
        return Err(MonarrError::Policy(format!(
            "MonarrSwarm Wall 3 rejected torrent '{}' with non-swarm info.source '{source}'",
            meta.info_hash_v1_hex
        )));
    };
    if short_id.trim().is_empty() {
        return Err(MonarrError::Policy(format!(
            "MonarrSwarm Wall 3 rejected torrent '{}' with empty '{SWARM_INFO_SOURCE_PREFIX}' suffix",
            meta.info_hash_v1_hex
        )));
    }
    for ann in meta.all_announce_urls() {
        reject_forbidden_url(&ann, bt_cfg, "torrent announce")?;
    }
    Ok(meta)
}

/// Validate an [`AddTransferRequest`] against Walls 1 and 3 before touching `monarr-bt`.
pub fn validate_swarm_request(
    req: &AddTransferRequest,
    bt_cfg: &BtNativeConfig,
) -> Result<Option<TorrentMetainfo>> {
    if let Some(hint) = req.tracker_hint.as_deref() {
        let trimmed = hint.trim();
        if !trimmed.is_empty() {
            reject_forbidden_url(trimmed, bt_cfg, "tracker_hint")?;
        }
    }
    match &req.source {
        TransferSource::NzbBytes(_) => Err(MonarrError::Policy(
            "MonarrSwarm Wall 1 rejected NZB source".into(),
        )),
        TransferSource::TorrentBytes(raw) => Ok(Some(validate_swarm_metainfo(raw, bt_cfg)?)),
        TransferSource::Magnet(uri) => {
            let trimmed = uri.trim();
            if is_swarm_manifest_uri(trimmed) {
                let host = extract_host_strict(trimmed).ok_or_else(|| {
                    MonarrError::Policy(
                        "MonarrSwarm Wall 1 rejected invalid or obfuscated manifest URI host"
                            .into(),
                    )
                })?;
                reject_forbidden_tracker_host(&host, "manifest URI host")?;
                let parsed = url::Url::parse(trimmed).map_err(|_| {
                    MonarrError::Policy("MonarrSwarm Wall 1 rejected invalid manifest URI".into())
                })?;
                for (k, v) in parsed.query_pairs() {
                    if k.eq_ignore_ascii_case("tr") {
                        reject_forbidden_url(&v, bt_cfg, "manifest URI tr")?;
                    }
                }
                return Ok(None);
            }
            let parsed = url::Url::parse(trimmed).map_err(|_| {
                MonarrError::Policy("MonarrSwarm Wall 1 rejected unparseable magnet URI".into())
            })?;
            let mut saw_swarm_tr = false;
            for (k, v) in parsed.query_pairs() {
                if k.eq_ignore_ascii_case("tr") {
                    reject_forbidden_url(&v, bt_cfg, "magnet tr")?;
                    if is_swarm_manifest_uri(&v) {
                        saw_swarm_tr = true;
                    }
                }
            }
            if !saw_swarm_tr {
                return Err(MonarrError::Policy(
                    "MonarrSwarm Wall 1 rejected non-swarm magnet URI; supply a monarr-swarm+https:// manifest or private MONARR-SWARM: .torrent".into(),
                ));
            }
            Ok(None)
        }
    }
}

/// Wall 4 hardlink safety boundary: open a file inside `seeds_dir` without following
/// symlinks (`O_NOFOLLOW` on Unix), rejecting absolute paths, `..`, and NUL bytes.
///
/// Phase 4 plugs in `monarr-bt`'s `break_hardlink_cow()` prior to any mutable write
/// on cross-seeded library inodes so external BTN/PTP files remain bit-for-bit intact.
pub fn open_seed_nofollow(seeds_dir: &Path, rel_path: &Path) -> Result<File> {
    if rel_path.as_os_str().is_empty()
        || rel_path.as_os_str().as_encoded_bytes().contains(&b'\0')
        || rel_path.is_absolute()
        || rel_path
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(MonarrError::Policy(format!(
            "MonarrSwarm Wall 4 rejected unsafe seed relative path '{}'",
            rel_path.display()
        )));
    }
    let meta_dir = fs::symlink_metadata(seeds_dir).map_err(|e| {
        MonarrError::Policy(format!(
            "MonarrSwarm Wall 4 seeds dir unavailable '{}': {e}",
            seeds_dir.display()
        ))
    })?;
    if meta_dir.file_type().is_symlink() || !meta_dir.is_dir() {
        return Err(MonarrError::Policy(format!(
            "MonarrSwarm Wall 4 rejected non-directory or symlink seeds root '{}'",
            seeds_dir.display()
        )));
    }
    let full = seeds_dir.join(rel_path);
    open_file_nofollow_readonly(&full)
}

#[cfg(unix)]
fn open_file_nofollow_readonly(path: &Path) -> Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(path)
        .map_err(|e| {
            MonarrError::Policy(format!(
                "MonarrSwarm Wall 4 O_NOFOLLOW open failed for '{}': {e}",
                path.display()
            ))
        })
}

#[cfg(not(unix))]
fn open_file_nofollow_readonly(path: &Path) -> Result<File> {
    let meta = fs::symlink_metadata(path).map_err(|e| {
        MonarrError::Policy(format!(
            "MonarrSwarm Wall 4 seed inspection failed for '{}': {e}",
            path.display()
        ))
    })?;
    if meta.file_type().is_symlink() {
        return Err(MonarrError::Policy(format!(
            "MonarrSwarm Wall 4 refused symlink '{}'",
            path.display()
        )));
    }
    File::open(path).map_err(|e| {
        MonarrError::Policy(format!(
            "MonarrSwarm Wall 4 open failed for '{}': {e}",
            path.display()
        ))
    })
}

fn open_temp_0600(path: &Path) -> std::io::Result<File> {
    let _ = fs::remove_file(path);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(path)
    }
    #[cfg(not(unix))]
    {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
    }
}

fn persist_torrent_0600(torrents_dir: &Path, info_hash: &str, bytes: &[u8]) -> Result<PathBuf> {
    let lower = info_hash.to_ascii_lowercase();
    if lower.is_empty() || !lower.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(MonarrError::Policy(
            "invalid info_hash for swarm torrent persistence".into(),
        ));
    }
    let dest = torrents_dir.join(format!("{lower}.torrent"));
    let tmp = torrents_dir.join(format!(".{lower}.{}.tmp", std::process::id()));
    let mut f = open_temp_0600(&tmp).map_err(|e| MonarrError::Transfer {
        backend: "monarr_swarm".into(),
        message: format!("failed creating torrent staging file: {e}"),
    })?;
    f.write_all(bytes).map_err(|e| MonarrError::Transfer {
        backend: "monarr_swarm".into(),
        message: format!("failed writing torrent bytes: {e}"),
    })?;
    f.sync_data().map_err(|e| MonarrError::Transfer {
        backend: "monarr_swarm".into(),
        message: format!("failed syncing torrent bytes: {e}"),
    })?;
    drop(f);
    set_permissions_mode(&tmp, 0o600)?;
    fs::rename(&tmp, &dest).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        MonarrError::Transfer {
            backend: "monarr_swarm".into(),
            message: format!("failed finalizing torrent file: {e}"),
        }
    })?;
    Ok(dest)
}

fn derive_manifest_key(uri: &str) -> String {
    use ring::digest::{digest, SHA256};
    let d = digest(&SHA256, uri.trim().as_bytes());
    hex::encode(&d.as_ref()[..20])
}

/// Isolated `TransferBackend` implementation for Monarr Mycelium (`TransferBackendKind::MonarrSwarm`).
pub struct MonarrSwarmBackend {
    paths: SwarmPaths,
    bt_cfg: BtNativeConfig,
    swarm_db: SwarmDb,
    catalog_db: SwarmCatalogDb,
    transfers: Arc<RwLock<HashMap<String, TransferInfo>>>,
}

impl MonarrSwarmBackend {
    pub fn new(
        paths: SwarmPaths,
        cfg: &SwarmConfig,
        swarm_db: SwarmDb,
        catalog_db: SwarmCatalogDb,
    ) -> Result<Self> {
        paths.ensure_dirs_0700()?;
        let bt_cfg = strict_swarm_bt_config(&paths, cfg);
        Ok(Self {
            paths,
            bt_cfg,
            swarm_db,
            catalog_db,
            transfers: Arc::new(RwLock::new(HashMap::new())),
        })
    }

    pub fn paths(&self) -> &SwarmPaths {
        &self.paths
    }

    pub fn bt_config(&self) -> &BtNativeConfig {
        &self.bt_cfg
    }

    pub fn swarm_db(&self) -> &SwarmDb {
        &self.swarm_db
    }

    pub fn catalog_db(&self) -> &SwarmCatalogDb {
        &self.catalog_db
    }
}

#[async_trait]
impl TransferBackend for MonarrSwarmBackend {
    fn kind(&self) -> TransferBackendKind {
        TransferBackendKind::MonarrSwarm
    }

    fn name(&self) -> &str {
        "monarr_swarm"
    }

    fn instance_id(&self) -> &str {
        "monarr_swarm"
    }

    async fn list_transfers(&self) -> Result<Vec<TransferInfo>> {
        let guard = self.transfers.read().await;
        Ok(guard.values().cloned().collect())
    }

    async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
        let key = info_hash.trim().to_ascii_lowercase();
        let guard = self.transfers.read().await;
        Ok(guard.get(&key).cloned())
    }

    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
        // Walls 1 & 3 enforced strictly fail-closed before touching disk or monarr-bt.
        let parsed_meta = validate_swarm_request(&req, &self.bt_cfg)?;
        let (info_hash, info_hash_v2, name, total_bytes, save_path) =
            match (&req.source, parsed_meta) {
                (TransferSource::TorrentBytes(raw), Some(meta)) => {
                    let hash = meta.info_hash_v1_hex.to_ascii_lowercase();
                    let hash_v2 = meta.info_hash_v2_hex.map(|s| s.to_ascii_lowercase());
                    persist_torrent_0600(&self.paths.torrents_dir(), &hash, raw)?;
                    (
                        hash,
                        hash_v2,
                        meta.name,
                        meta.total_size,
                        req.save_path.unwrap_or_else(|| self.paths.seeds_dir()),
                    )
                }
                (TransferSource::Magnet(uri), None) => (
                    derive_manifest_key(uri),
                    None,
                    uri.trim().to_string(),
                    0,
                    req.save_path.unwrap_or_else(|| self.paths.seeds_dir()),
                ),
                _ => {
                    return Err(MonarrError::Policy(
                        "MonarrSwarm rejected unsupported transfer source".into(),
                    ));
                }
            };

        let info = TransferInfo {
            id: info_hash.clone(),
            info_hash: info_hash.clone(),
            info_hash_v2,
            name,
            backend: TransferBackendKind::MonarrSwarm,
            instance_id: "monarr_swarm".to_string(),
            state: if req.paused {
                TransferState::Paused
            } else {
                TransferState::Queued
            },
            is_private: true,
            total_bytes,
            save_path,
            category: req.category,
            tags: req.tags,
            added_at: Utc::now(),
            ..TransferInfo::default()
        };
        self.transfers.write().await.insert(info_hash, info.clone());
        Ok(info)
    }

    async fn control_transfer(
        &self,
        info_hash: &str,
        action: TransferAction,
        _delete_policy: DeletePolicy,
    ) -> Result<()> {
        let key = info_hash.trim().to_ascii_lowercase();
        let mut guard = self.transfers.write().await;
        match action {
            TransferAction::Pause => {
                if let Some(entry) = guard.get_mut(&key) {
                    entry.state = TransferState::Paused;
                    return Ok(());
                }
            }
            TransferAction::Resume => {
                if let Some(entry) = guard.get_mut(&key) {
                    entry.state = TransferState::Seeding;
                    return Ok(());
                }
            }
            TransferAction::Remove => {
                if guard.remove(&key).is_some() {
                    return Ok(());
                }
            }
            TransferAction::Recheck => {
                if guard.contains_key(&key) {
                    return Ok(());
                }
            }
        }
        Err(MonarrError::NotFound(format!(
            "swarm transfer '{key}' not found"
        )))
    }

    async fn health_check(&self) -> Result<()> {
        if monarr_bt::PUBLIC_DISCOVERY_COMPILED {
            return Err(MonarrError::Policy(
                "MonarrSwarm refuses public discovery builds (PUBLIC_DISCOVERY_COMPILED == true)"
                    .into(),
            ));
        }
        let s_ok = self.swarm_db.integrity_check().await?;
        let c_ok = self.catalog_db.integrity_check().await?;
        if s_ok != "ok" || c_ok != "ok" {
            return Err(MonarrError::Database(format!(
                "swarm DB integrity check failed: swarm={s_ok}, catalog={c_ok}"
            )));
        }
        Ok(())
    }

    async fn client_version(&self) -> Option<ClientVersionInfo> {
        Some(ClientVersionInfo {
            backend: TransferBackendKind::MonarrSwarm,
            instance_id: "monarr_swarm".to_string(),
            client_name: "Monarr Mycelium".to_string(),
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            api_version: Some("swarm-v1".to_string()),
            engine_version: Some("monarr-bt".to_string()),
            read_only: false,
            reachable: true,
            error: None,
        })
    }
}
