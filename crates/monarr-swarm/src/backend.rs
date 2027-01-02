//! `MonarrSwarmBackend`: isolated `TransferBackend` enforcing the 4 Hard BTN/PTP
//! Isolation Walls for Monarr Mycelium.
//!
//! Wall 1 — Routing Interlock:
//!   Only validated, private Hybrid .torrent payloads may be staged locally.
//!   Manifest resolution and active transfers require a live peer transport. Immutably refuses `broadcasthe.net`, `landof.tv`,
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
//!   as the read boundary for `swarm-data/seeds/`. The ingest service uses the same
//!   directory descriptors to detach shared inodes before a piece rewrite.

use crate::db::{ensure_dir_0700, set_permissions_mode, SwarmCatalogDb, SwarmDb};
use crate::peer_transport::SwarmPeerTransport;
use async_trait::async_trait;
use chrono::Utc;
use monarr_bt::config::{BtNativeConfig, PrivateTrackerMode};
use monarr_bt::policy::{check_swarm_endpoint, check_tracker_url_policy};
use monarr_core::{
    AddTransferRequest, ClientVersionInfo, DeletePolicy, MonarrError, Result, TransferAction,
    TransferBackend, TransferBackendKind, TransferInfo, TransferSource, TransferState,
};
use monarr_metainfo::bencode::{decode_strict, BencodeValue};
use monarr_metainfo::metainfo::{TorrentMetainfo, TorrentVersion};
use rusqlite::params;
use std::fs::{self, File};
use std::io::Write;

pub(crate) mod files;
mod repairs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

/// Canonical URI scheme reserved exclusively for Monarr Mycelium manifests.
pub const SWARM_MANIFEST_SCHEME: &str = "monarr-swarm+https://";
/// Required `info.source` prefix enforcing distinct swarm infohashes (Wall 3).
pub use monarr_maker::SWARM_INFO_SOURCE_PREFIX;

// A feature-unified build must never ship a public discovery engine with Mycelium.
const _: () = assert!(!monarr_bt::PUBLIC_DISCOVERY_COMPILED);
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

    /// The embedded CLI compares directory identities without sending paths
    /// to the daemon or opening either database.
    #[cfg(unix)]
    pub fn root_identity(&self) -> std::io::Result<[u64; 2]> {
        use std::os::unix::fs::MetadataExt;
        let dir = self.root.metadata()?;
        if !dir.is_dir() {
            return Err(std::io::ErrorKind::NotADirectory.into());
        }
        Ok([dir.dev(), dir.ino()])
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
        monarr_storage::payload::guard_legacy_path(&self.root)?;
        monarr_storage::payload::guard_legacy_path(self.seeds_dir())?;
        monarr_storage::payload::guard_legacy_path(self.torrents_dir())?;
        monarr_storage::payload::guard_legacy_path(self.keys_dir())?;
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
    raw.trim()
        .get(..SWARM_MANIFEST_SCHEME.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(SWARM_MANIFEST_SCHEME))
}

fn validate_manifest_uri(uri: &str, cfg: &BtNativeConfig) -> Result<()> {
    if !is_swarm_manifest_uri(uri) {
        return Err(MonarrError::Policy(
            "MonarrSwarm requires a private manifest URL".into(),
        ));
    }
    check_swarm_endpoint(uri)?;
    check_tracker_url_policy(uri, cfg)?;
    let parsed = url::Url::parse(uri)
        .map_err(|_| MonarrError::Policy("MonarrSwarm rejected invalid manifest URI".into()))?;
    if parsed.query_pairs().any(|(k, _)| {
        matches!(
            k.to_ascii_lowercase().as_str(),
            "tr" | "ws" | "as" | "xs" | "x.pe"
        )
    }) {
        return Err(MonarrError::Policy(
            "MonarrSwarm manifest may not specify external peers or trackers".into(),
        ));
    }
    Ok(())
}

/// Validate a `.torrent` payload against MonarrSwarm Walls 1 and 3.
pub fn validate_swarm_metainfo(raw: &[u8], _bt_cfg: &BtNativeConfig) -> Result<TorrentMetainfo> {
    let meta = TorrentMetainfo::from_bytes(raw)?;
    if !meta.is_private || meta.protocol_version != TorrentVersion::Hybrid {
        return Err(MonarrError::Policy(
            "MonarrSwarm requires a private Hybrid torrent".into(),
        ));
    }
    let short = meta
        .source
        .as_deref()
        .and_then(|s| s.strip_prefix(SWARM_INFO_SOURCE_PREFIX))
        .ok_or_else(|| MonarrError::Policy("MonarrSwarm requires its reserved source".into()))?;
    monarr_maker::validate_swarm_id_short(short)?;
    // The signed info hash does not cover top-level tracker/webseed URLs or comments.
    // Only accept the metadata envelope emitted by the private maker.
    let root = decode_strict(raw)?;
    let fields = root
        .as_dict()
        .ok_or_else(|| MonarrError::Parse("missing torrent dictionary".into()))?;
    if fields.keys().any(|k| {
        !matches!(
            k.as_slice(),
            b"created by" | b"creation date" | b"info" | b"piece layers"
        )
    }) {
        return Err(MonarrError::Policy(
            "MonarrSwarm forbids trackers, web seeds and extra metadata".into(),
        ));
    }
    if let Some(creator) = root.dict_get("created by") {
        let text = creator
            .as_bytes()
            .and_then(|b| std::str::from_utf8(b).ok())
            .ok_or_else(|| MonarrError::Policy("invalid creator".into()))?;
        monarr_maker::validate_swarm_creator(text)?;
    }
    if root
        .dict_get("info")
        .and_then(|info| info.dict_get("entropy"))
        .and_then(BencodeValue::as_int)
        .is_none_or(|entropy| entropy <= 0)
    {
        return Err(MonarrError::Policy(
            "MonarrSwarm requires info entropy".into(),
        ));
    }
    Ok(meta)
}

/// Validate an [`AddTransferRequest`] against Walls 1 and 3 before touching `monarr-bt`.
pub fn validate_swarm_request(
    req: &AddTransferRequest,
    bt_cfg: &BtNativeConfig,
) -> Result<Option<TorrentMetainfo>> {
    if req.tags.iter().any(|tag| {
        matches!(
            tag.trim().to_ascii_lowercase().as_str(),
            "btn" | "ptp" | "exclusive" | "no-swarm" | "no-mycelium"
        )
    }) {
        return Err(MonarrError::Policy(
            "MonarrSwarm denied by source tags".into(),
        ));
    }
    if req
        .save_path
        .as_ref()
        .is_some_and(|p| *p != bt_cfg.download_dir)
        || req.download_path.is_some()
        || req.skip_hash_check
    {
        return Err(MonarrError::Policy(
            "MonarrSwarm requires isolated seed storage and hash verification".into(),
        ));
    }
    if let Some(hint) = req
        .tracker_hint
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
    {
        if is_swarm_manifest_uri(hint) {
            validate_manifest_uri(hint, bt_cfg)?;
        } else {
            check_swarm_endpoint(hint)?;
            check_tracker_url_policy(hint, bt_cfg)?;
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
                validate_manifest_uri(trimmed, bt_cfg)?;
                return Ok(None);
            }
            let parsed = url::Url::parse(trimmed).map_err(|_| {
                MonarrError::Policy("MonarrSwarm rejected unparseable magnet URI".into())
            })?;
            if parsed.scheme() != "magnet" {
                return Err(MonarrError::Policy(
                    "MonarrSwarm rejected non-magnet URI".into(),
                ));
            }
            let mut saw_swarm_tr = false;
            for (k, v) in parsed.query_pairs() {
                match k.to_ascii_lowercase().as_str() {
                    "tr" => {
                        validate_manifest_uri(&v, bt_cfg)?;
                        saw_swarm_tr = true;
                    }
                    "xt" | "dn" | "xl" => {}
                    _ => {
                        return Err(MonarrError::Policy(
                            "MonarrSwarm rejected external magnet parameters".into(),
                        ))
                    }
                }
            }
            if !saw_swarm_tr {
                return Err(MonarrError::Policy(
                    "MonarrSwarm magnet requires a private manifest".into(),
                ));
            }
            Ok(None)
        }
    }
}

/// Anchor every path component to a directory descriptor, including for write-time CoW.
/// A symlink in an intermediate component cannot redirect the leaf open.
#[cfg(unix)]
pub(crate) fn seed_parent<'a>(
    seeds_dir: &Path,
    rel: &'a Path,
) -> Result<(File, &'a std::ffi::OsStr)> {
    use rustix::fs::{open, openat, Mode, OFlags};
    crate::ingest::validate_safe_seed_rel_path(rel)?;
    // A nested directory may have been enrolled since startup. Recheck
    // the whole path on both legacy reads and descriptor-relative writes.
    monarr_storage::payload::guard_legacy_path(seeds_dir.join(rel))?;
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut dir = open(seeds_dir, flags, Mode::empty()).map_err(std::io::Error::from)?;
    let mut parts = rel.components();
    let name = parts
        .next_back()
        .ok_or_else(|| MonarrError::Policy("empty seed path".into()))?;
    for part in parts {
        dir = openat(&dir, part.as_os_str(), flags, Mode::empty()).map_err(std::io::Error::from)?;
    }
    Ok((dir.into(), name.as_os_str()))
}

#[cfg(unix)]
pub(crate) fn open_seed_at(dir: &File, name: &std::ffi::OsStr, write: bool) -> Result<File> {
    use rustix::fs::{openat, Mode, OFlags};
    let mode = if write { OFlags::RDWR } else { OFlags::RDONLY };
    let file = File::from(
        openat(
            dir,
            name,
            mode | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(std::io::Error::from)?,
    );
    if !file.metadata()?.is_file() {
        return Err(MonarrError::Policy("seed must be a regular file".into()));
    }
    Ok(file)
}

/// Open a regular seed file relative to its isolated root, refusing symlinks and traversal.
pub fn open_seed_nofollow(seeds_dir: &Path, rel_path: &Path) -> Result<File> {
    #[cfg(unix)]
    {
        let (dir, name) = seed_parent(seeds_dir, rel_path)?;
        open_seed_at(&dir, name, false)
    }
    #[cfg(not(unix))]
    {
        let full = crate::ingest::verify_seed_ancestors_no_symlink(seeds_dir, rel_path)?;
        monarr_storage::payload::guard_legacy_path(&full)?;
        if !fs::symlink_metadata(&full)?.is_file() {
            return Err(MonarrError::Policy("seed must be a regular file".into()));
        }
        Ok(File::open(full)?)
    }
}

fn open_temp_0600(path: &Path) -> std::io::Result<File> {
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
    monarr_storage::payload::guard_legacy_path(torrents_dir)?;
    ensure_dir_0700(torrents_dir)?;
    let dest = torrents_dir.join(format!("{lower}.torrent"));
    let tmp = torrents_dir.join(format!(".{lower}.{}.tmp", uuid::Uuid::new_v4()));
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
    #[cfg(unix)]
    File::open(torrents_dir)?.sync_all()?;
    Ok(dest)
}

const NO_TRANSPORT: &str =
    "Mycelium peer transport unavailable. Only paused, local .torrent staging is supported.";

fn transport_unavailable() -> MonarrError {
    MonarrError::Transfer {
        backend: "monarr_swarm".into(),
        message: NO_TRANSPORT.into(),
    }
}

fn stage_db_error(err: rusqlite::Error) -> MonarrError {
    MonarrError::Database(format!("swarm staging: {err}"))
}

/// Isolated `TransferBackend` implementation for Monarr Mycelium (`TransferBackendKind::MonarrSwarm`).
pub struct MonarrSwarmBackend {
    paths: SwarmPaths,
    bt_cfg: BtNativeConfig,
    /// A review must not cross a close and reopen of the same profile.
    pub(crate) control_generation: uuid::Uuid,
    swarm_db: SwarmDb,
    catalog_db: SwarmCatalogDb,
    live_transport: RwLock<Option<Arc<SwarmPeerTransport>>>,
    pub(crate) stop: tokio_util::sync::CancellationToken,
    in_flight: Arc<
        tokio::sync::Mutex<
            std::collections::BTreeMap<String, (String, tokio_util::sync::CancellationToken)>,
        >,
    >,
}

const MAX_DOWNLOAD_ROUNDS: usize = 3;
const DOWNLOAD_RETRY_BACKOFF: std::time::Duration = std::time::Duration::from_secs(5);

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
            control_generation: uuid::Uuid::new_v4(),
            swarm_db,
            catalog_db,
            live_transport: RwLock::new(None),
            stop: tokio_util::sync::CancellationToken::new(),
            in_flight: Arc::new(tokio::sync::Mutex::new(std::collections::BTreeMap::new())),
        })
    }

    /// Attach a live authenticated [`SwarmPeerTransport`] (`SwarmNoise` over TCP).
    pub async fn attach_live_transport(&self, transport: Arc<SwarmPeerTransport>) {
        if let Ok(mut guard) = self.live_transport.write() {
            *guard = Some(transport);
        }
    }

    /// Returns `true` only when a live authenticated [`SwarmPeerTransport`] is attached.
    pub fn has_live_transport(&self) -> bool {
        self.live_transport
            .read()
            .ok()
            .is_some_and(|guard| guard.is_some())
    }

    pub(crate) fn live_transport_arc(&self) -> Option<Arc<SwarmPeerTransport>> {
        self.current_transport()
    }

    fn current_transport(&self) -> Option<Arc<SwarmPeerTransport>> {
        self.live_transport
            .read()
            .ok()
            .and_then(|guard| guard.clone())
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

    // Only sanitized display names derived from validated local .torrent metainfo (never HTTP inputs).
    async fn staged(&self, hash: Option<String>, inventory: bool) -> Result<Vec<TransferInfo>> {
        let seeds = std::path::absolute(self.paths.seeds_dir())?;
        let torrents_dir = self.paths.torrents_dir();
        let live = self.has_live_transport();
        let cfg = self.bt_cfg.clone();
        let rows = self
            .swarm_db
            .call_conn(move |conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT info_hash_v1, info_hash_v2, total_bytes, added_at,
                                state, downloaded_bytes, uploaded_bytes,
                                verified_pieces, total_pieces, last_error, verified_map, submission_marker,
                                broker_seed IS NOT NULL
                         FROM swarm_staged_torrents WHERE ?1 IS NULL OR info_hash_v1=?1
                         ORDER BY added_at, info_hash_v1",
                    )
                    .map_err(stage_db_error)?;
                let rows = stmt
                    .query_map([hash], |row| {
                        let hash: String = row.get(0)?;
                        let hash_v2: String = row.get(1)?;
                        let total_bytes: u64 = row.get(2)?;
                        let ts: i64 = row.get(3)?;
                        let raw_state: String = row.get(4)?;
                        let downloaded_bytes: u64 = row.get::<_, i64>(5)?.max(0) as u64;
                        let uploaded_bytes: u64 = row.get::<_, i64>(6)?.max(0) as u64;
                        let verified_pieces: i64 = row.get(7)?;
                        let total_pieces: i64 = row.get(8)?;
                        let last_error: Option<String> = row.get(9)?;
                        let added_at = chrono::DateTime::from_timestamp(ts, 0)
                            .ok_or(rusqlite::Error::IntegralValueOutOfRange(3, ts))?;
                        let (state, client_state, error_message) =
                            if live || raw_state == "verifying" || raw_state == "error" {
                                let st = match raw_state.as_str() {
                                    "seeding" => TransferState::Seeding,
                                    "verifying" => TransferState::Checking,
                                    "downloading" => TransferState::Downloading,
                                    "error" => TransferState::Error,
                                    _ => TransferState::Paused,
                                };
                                (st, Some(raw_state), last_error)
                            } else {
                                // Fail-closed: never report active or seeding without a live transport.
                                (
                                    TransferState::Paused,
                                    Some("staged_transport_unavailable".into()),
                                    Some(NO_TRANSPORT.into()),
                                )
                            };
                        let progress = if total_pieces > 0 {
                            (verified_pieces.max(0) as f64 / total_pieces as f64).clamp(0.0, 1.0)
                        } else if state == TransferState::Seeding {
                            1.0
                        } else {
                            0.0
                        };
                        let ratio = if total_bytes > 0 {
                            uploaded_bytes as f64 / total_bytes as f64
                        } else {
                            0.0
                        };
                        let bits = row.get::<_, Option<Vec<u8>>>(10)?;
                        let display_name = format!("Staged private torrent {hash}");
                        Ok((
                            TransferInfo {
                                id: hash.clone(),
                                name: display_name,
                                info_hash: hash,
                                info_hash_v2: Some(hash_v2),
                                total_bytes,
                                downloaded_bytes,
                                uploaded_bytes,
                                progress,
                                ratio,
                                // A connection history is not a live seed count.
                                num_seeds: None,
                                added_at,

                                backend: TransferBackendKind::MonarrSwarm,
                                instance_id: "monarr_swarm".into(),
                                tags: row.get::<_,Option<String>>(11)?.into_iter().collect(),
                                state,
                                client_state,
                                error_message,
                                pieces_have: (total_pieces > 0)
                                    .then_some(verified_pieces.max(0) as u64),
                                pieces_num: (total_pieces > 0)
                                    .then_some(total_pieces.max(0) as u64),
                                is_private: true,
                                ..TransferInfo::default()
                            },
                            bits,
                            row.get::<_, bool>(12)?,
                        ))
                    })
                    .map_err(stage_db_error)?;
                rows.collect::<rusqlite::Result<Vec<_>>>()
                    .map_err(stage_db_error)
            })
            .await?;
        // Do not hold the SQLite actor during file reads or metainfo parsing.
        tokio::task::spawn_blocking(move || {
            rows.into_iter()
                .map(|(mut row, bits, managed)| {
                    // A broker handle gives no authority over local paths.
                    // Never let a coincidental file in seeds/ stand in for it.
                    if inventory && managed {
                        return Err(MonarrError::Policy(
                            "Read-only broker seeds have no local file removal inventory.".into(),
                        ));
                    }
                    files::describe(
                        &mut row,
                        bits.as_deref(),
                        &seeds,
                        &torrents_dir,
                        &cfg,
                        inventory,
                    )?;
                    if managed {
                        row.save_path.clear();
                    }
                    Ok(row)
                })
                .collect()
        })
        .await
        .map_err(|_| MonarrError::Internal("Mycelium file inspection interrupted".into()))?
    }

    fn spawn_download(
        &self,
        transport: Arc<SwarmPeerTransport>,
        info_hash: String,
        my_gen: String,
    ) {
        let paths = self.paths.clone();
        let db = self.swarm_db.clone();
        let in_flight = Arc::clone(&self.in_flight);
        let cancel = self.stop.child_token();
        tokio::spawn(async move {
            {
                let mut guard = in_flight.lock().await;
                // A delayed spawn must not cancel a newer download.
                if !transport
                    .is_current_download(&info_hash, &my_gen)
                    .await
                    .unwrap_or(false)
                {
                    return;
                }
                if let Some((_, existing)) =
                    guard.insert(info_hash.clone(), (my_gen.clone(), cancel.clone()))
                {
                    existing.cancel();
                }
            }
            let res =
                Self::drive_download_inner(paths, &transport, &info_hash, cancel, &my_gen).await;
            if let Err(err) = res {
                let ih = info_hash.clone();
                let msg = err.to_string();
                let expected = my_gen.clone();
                let _ = db
                    .call_conn(move |conn| {
                        conn.execute(
                            "UPDATE swarm_staged_torrents
                             SET state = 'error', last_error = ?2
                             WHERE info_hash_v1 = ?1 AND generation=?3 AND broker_seed IS NULL
                               AND state IN ('downloading', 'verifying')",
                            params![ih, msg, expected],
                        )
                        .map_err(stage_db_error)?;
                        Ok(())
                    })
                    .await;
            }
            let mut guard = in_flight.lock().await;
            if guard.get(&info_hash).is_some_and(|(g, _)| *g == my_gen) {
                guard.remove(&info_hash);
            }
        });
    }

    async fn drive_download_inner(
        paths: SwarmPaths,
        transport: &SwarmPeerTransport,
        info_hash: &str,
        cancel: tokio_util::sync::CancellationToken,
        generation: &str,
    ) -> Result<()> {
        let key = info_hash.to_owned();
        let torrent_bytes =
            tokio::task::spawn_blocking(move || files::read_torrent(&paths.torrents_dir(), &key))
                .await
                .map_err(|_| MonarrError::Internal("Mycelium torrent load interrupted".into()))??;
        let mut last_err = None;
        for round in 0..MAX_DOWNLOAD_ROUNDS {
            if cancel.is_cancelled() {
                return Ok(());
            }
            tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                _ = transport.refresh_peer_addrs() => {}
            }
            let peers = transport.peer_addrs().await;
            let iter_peers = &peers;
            if peers.is_empty() {
                last_err = Some(MonarrError::Transfer {
                    backend: "monarr_swarm".into(),
                    message: "No peer address available. Check Mycelium peers, then choose Resume."
                        .into(),
                });
            }
            let mut standing_refusals = 0usize;
            for addr in iter_peers {
                if cancel.is_cancelled() {
                    return Ok(());
                }
                match transport
                    .download_for_generation(
                        *addr,
                        info_hash,
                        &torrent_bytes,
                        cancel.clone(),
                        generation,
                    )
                    .await
                {
                    Ok(report) if report.state == "seeding" || report.state == "paused" => {
                        return Ok(());
                    }
                    Ok(report) => {
                        last_err = Some(MonarrError::Transfer {
                            backend: "monarr_swarm".into(),
                            message: format!(
                                "peer {addr} had {}/{} pieces",
                                report.verified_pieces, report.total_pieces
                            ),
                        });
                    }
                    Err(e) => {
                        // Assembly can fail after the last piece. Another peer cannot
                        // fix local storage and must not restart a superseded worker.
                        if !transport
                            .is_current_download(info_hash, generation)
                            .await
                            .unwrap_or(false)
                        {
                            return Err(e);
                        }
                        if is_standing_refusal_error(&e) {
                            standing_refusals += 1;
                        }
                        last_err = Some(e);
                    }
                }
            }
            // Non-transient standing refusal across every reachable peer: fail fast to 'error'
            // instead of looping through retry rounds stuck in 'downloading'.
            if !iter_peers.is_empty() && standing_refusals == iter_peers.len() {
                break;
            }
            if round + 1 < MAX_DOWNLOAD_ROUNDS && !cancel.is_cancelled() {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Ok(()),
                    _ = tokio::time::sleep(DOWNLOAD_RETRY_BACKOFF) => {}
                }
            }
        }
        if let Some(err) = last_err {
            return Err(err);
        }
        Ok(())
    }
}

/// Returns `true` when an error represents a non-transient standing/auth refusal from a peer.
fn is_standing_refusal_error(err: &MonarrError) -> bool {
    let s = err.to_string();
    s.contains("PARTITION_GRACE_72H")
        || s.contains("peer standing forbids")
        || s.contains("REVOKED")
        || s.contains("SUBNET_SUSPENDED")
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
        self.staged(None, false).await
    }

    async fn removal_inventory(&self, with_files: bool) -> Result<Vec<TransferInfo>> {
        self.staged(None, with_files).await
    }

    async fn get_transfer(&self, info_hash: &str) -> Result<Option<TransferInfo>> {
        Ok(self
            .staged(Some(info_hash.trim().to_ascii_lowercase()), false)
            .await?
            .pop())
    }

    async fn piece_states(&self, info_hash: &str) -> Result<Vec<u8>> {
        use monarr_bt::mycelium::Bitfield;
        let key = info_hash.trim().to_ascii_lowercase();
        self.swarm_db.call_conn(move |conn|{
            let (n,have,map):(usize,usize,Option<Vec<u8>>)=conn.query_row(
                "SELECT total_pieces,verified_pieces,verified_map FROM swarm_staged_torrents WHERE info_hash_v1=?1",
                [key], |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))
            ).map_err(|e|match e{rusqlite::Error::QueryReturnedNoRows=>MonarrError::NotFound("Mycelium transfer not found".into()),other=>stage_db_error(other)})?;
            if n>monarr_metainfo::metainfo::MAX_TORRENT_PIECES || have>n{return Err(MonarrError::Policy("invalid Mycelium piece counts".into()));}
            let bits=match map {
                Some(bytes) if !bytes.is_empty()=>Bitfield::from_wire_bytes(&bytes,n)?,
                _ if have==0=>Bitfield::new(n),
                _ if have==n=>Bitfield::full(n),
                _=>return Err(MonarrError::Policy("Recheck to rebuild the Mycelium piece map".into())),
            };
            if bits.count_ones()!=have{return Err(MonarrError::Policy("inconsistent Mycelium piece map".into()));}
            Ok((0..n).map(|i|if bits.has(i as u32){2}else{0}).collect())
        }).await
    }

    async fn inspect_transfer(&self, info_hash: &str) -> Result<monarr_core::TransferDetailView> {
        let info = self
            .get_transfer(info_hash)
            .await?
            .ok_or_else(|| MonarrError::NotFound("staged swarm torrent not found".into()))?;
        // A completed catalog grab needs the verified, absolute file inventory
        // for import. Keep ordinary listings and unbound seeds display-only.
        let info = if !info.tags.is_empty()
            && info.progress == 1.0
            && info.state == TransferState::Seeding
        {
            self.staged(Some(info.info_hash), true)
                .await?
                .pop()
                .ok_or_else(|| MonarrError::NotFound("staged swarm torrent not found".into()))?
        } else {
            info
        };
        Ok(monarr_core::TransferDetailView {
            infohash_v1: Some(info.info_hash.clone()),
            info_hash_v2: info.info_hash_v2.clone(),
            piece_size: info.piece_size,
            pieces_have: info.pieces_have,
            pieces_num: info.pieces_num,
            addition_date: Some(info.added_at.timestamp()),
            info,
            ..Default::default()
        })
    }

    async fn add_transfer(&self, req: AddTransferRequest) -> Result<TransferInfo> {
        let meta = validate_swarm_request(&req, &self.bt_cfg)?.ok_or_else(transport_unavailable)?;
        let transport = self.current_transport();
        if !req.paused && transport.is_none() {
            return Err(transport_unavailable());
        }
        let TransferSource::TorrentBytes(raw) = req.source else {
            return Err(transport_unavailable());
        };
        let hash = meta.info_hash_v1_hex;
        let hash_v2 = meta
            .info_hash_v2_hex
            .ok_or_else(|| MonarrError::Policy("missing v2 info hash".into()))?;
        let total_pieces = i64::try_from(meta.pieces_v1.len()).unwrap_or(0);
        let initial_state = if req.paused { "paused" } else { "downloading" };
        let dir = self.paths.torrents_dir();
        let key = hash.clone();
        let generation = uuid::Uuid::new_v4().simple().to_string();
        let initial_generation = generation.clone();
        // Preserve only the local submission receipt across polls and restarts.
        // Never copy arbitrary indexer tags into swarm metadata.
        let marker = req
            .tags
            .iter()
            .rev()
            .find(|tag| {
                tag.strip_prefix("monarr-")
                    .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
            })
            .cloned();
        self.swarm_db
            .call_conn(move |conn| {
                let tx = conn.transaction().map_err(stage_db_error)?;
                let inserted = tx
                    .execute(
                        "INSERT INTO swarm_staged_torrents(
                            info_hash_v1, info_hash_v2, total_bytes, added_at,
                            state, total_pieces, generation, submission_marker
                         )
                         SELECT ?1,?2,?3,?4,?5,?6,?7,?8 FROM swarm_controls WHERE singleton=1 AND cryo=0
                           AND NOT EXISTS (SELECT 1 FROM swarm_broker_seed_reservations
                                           WHERE info_hash_v1=?1 OR info_hash_v2=?2)
                         ON CONFLICT DO NOTHING",
                        params![
                            key,
                            hash_v2,
                            meta.total_size,
                            Utc::now().timestamp(),
                            initial_state,
                            total_pieces, initial_generation, marker,
                        ],
                    )
                    .map_err(stage_db_error)?;
                if inserted != 1 {
                    return Err(MonarrError::Policy(
                        "staging paused or torrent already staged".into(),
                    ));
                }
                persist_torrent_0600(&dir, &key, &raw)?;
                tx.commit().map_err(stage_db_error)
            })
            .await?;
        if !req.paused {
            if let Some(t) = transport {
                self.spawn_download(t, hash.clone(), generation);
            }
        }
        self.get_transfer(&hash)
            .await?
            .ok_or_else(|| MonarrError::NotFound("staged torrent removed".into()))
    }

    async fn add_bound_transfer(
        &self,
        req: AddTransferRequest,
    ) -> std::result::Result<TransferInfo, monarr_core::traits::TransferSubmissionError> {
        use monarr_core::traits::TransferSubmissionError::Rejected;
        // A paused staging row alone is never a receipt for an automated grab.
        if req.paused || self.current_transport().is_none() {
            return Err(Rejected(transport_unavailable()));
        }
        let meta = validate_swarm_request(&req, &self.bt_cfg)
            .map_err(Rejected)?
            .ok_or_else(|| Rejected(transport_unavailable()))?;
        let TransferSource::TorrentBytes(raw) = &req.source else {
            return Err(Rejected(transport_unavailable()));
        };
        let manifest:String=self.catalog_db.call_conn(move|c|{
            c.query_row("SELECT manifest_json FROM catalog_releases WHERE info_hash_v1=?1 AND info_hash_v2=?2 AND quarantined_state='active'",
              params![meta.info_hash_v1_hex,meta.info_hash_v2_hex],|r|r.get(0)).map_err(stage_db_error)
        }).await.map_err(Rejected)?;
        let release = crate::catalog::ReleaseManifest::from_bounded_json(manifest.as_bytes())
            .map_err(Rejected)?;
        crate::catalog::verify_torrent_for_manifest(release.payload(), raw).map_err(Rejected)?;
        self.add_transfer(req).await.map_err(Into::into)
    }

    async fn reannounce_transfer(&self, _info_hash: &str) -> Result<()> {
        Err(transport_unavailable())
    }

    async fn control_transfer(
        &self,
        info_hash: &str,
        action: TransferAction,
        delete_policy: DeletePolicy,
    ) -> Result<()> {
        let key = info_hash.trim().to_ascii_lowercase();
        let found = match action {
            TransferAction::Pause => {
                if let Some((_, tok)) = self.in_flight.lock().await.get(&key) {
                    tok.cancel();
                }
                self.swarm_db
                    .call_conn(move |conn| {
                        conn.execute(
                            "UPDATE swarm_staged_torrents SET state='paused',generation=lower(hex(randomblob(16))) WHERE info_hash_v1=?1",
                            [key],
                        )
                        .map(|n| n == 1)
                        .map_err(stage_db_error)
                    })
                    .await?
            }
            TransferAction::Resume => {
                let Some(transport) = self.current_transport() else {
                    return Err(transport_unavailable());
                };
                let lookup = key.clone();
                let counts: Option<(i64, i64, String, bool)> = self
                    .swarm_db
                    .call_conn(move |conn| {
                        let row = conn
                            .query_row(
                                "SELECT verified_pieces, total_pieces, generation, broker_seed IS NOT NULL
                                 FROM swarm_staged_torrents WHERE info_hash_v1=?1",
                                [lookup],
                                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                            );
                        match row {
                            Ok(v) => Ok(Some(v)),
                            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                            Err(e) => Err(stage_db_error(e)),
                        }
                    })
                    .await?;
                let Some((verified, total, previous, managed)) = counts else {
                    return Err(MonarrError::NotFound(
                        "staged swarm torrent not found".into(),
                    ));
                };
                if managed || (total > 0 && verified >= total) {
                    // Managed seeds always need a live broker read, even when
                    // startup or a previous failure cleared the verified map.
                    // A complete legacy transfer may need interrupted assembly.
                    let (have, needed, _) = transport.recheck_generation(&key, previous).await?;
                    if have != needed || needed == 0 {
                        if managed {
                            return Err(MonarrError::Policy(
                                "The read-only seed is incomplete. Check the storage binding."
                                    .into(),
                            ));
                        }
                        return Err(MonarrError::Policy(
                            "Files changed since the last check. Resume again to fetch missing pieces.".into(),
                        ));
                    }
                } else {
                    let dl_key = key.clone();
                    let generation = uuid::Uuid::new_v4().simple().to_string();
                    let next = generation.clone();
                    let changed = self.swarm_db.call_conn(move |conn| {
                        conn.execute(
                            "UPDATE swarm_staged_torrents SET state='downloading', generation=?3, last_error=NULL
                             WHERE info_hash_v1=?1 AND generation=?2 AND broker_seed IS NULL
                               AND (SELECT cryo=0 FROM swarm_controls WHERE singleton=1)",
                            params![dl_key,previous,next],
                        ).map_err(stage_db_error)
                    }).await?;
                    if changed != 1 {
                        return Err(MonarrError::Policy(
                            "Transfer changed or sharing is frozen. Refresh before resuming."
                                .into(),
                        ));
                    }
                    self.spawn_download(transport, key.clone(), generation);
                }
                true
            }
            TransferAction::Recheck => {
                let Some(transport) = self.current_transport() else {
                    return Err(transport_unavailable());
                };
                transport.recheck_torrent(&key).await?;
                true
            }
            TransferAction::Remove => {
                if delete_policy != DeletePolicy::TorrentOnly {
                    return Err(MonarrError::Policy(
                        "only removing a staging entry is supported".into(),
                    ));
                }
                if let Some((_, tok)) = self.in_flight.lock().await.get(&key) {
                    tok.cancel();
                }
                self.swarm_db
                    .call_conn(move |conn| {
                        conn.execute(
                            "DELETE FROM swarm_staged_torrents WHERE info_hash_v1=?1",
                            [key],
                        )
                        .map(|n| n == 1)
                        .map_err(stage_db_error)
                    })
                    .await?
            }
        };
        if !found {
            return Err(MonarrError::NotFound(
                "staged swarm torrent not found".into(),
            ));
        }
        Ok(())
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
        let reachable = self.has_live_transport();
        Some(ClientVersionInfo {
            backend: TransferBackendKind::MonarrSwarm,
            instance_id: "monarr_swarm".to_string(),
            client_name: "Monarr Mycelium".to_string(),
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            api_version: Some("swarm-v1".to_string()),
            engine_version: None,
            read_only: false,
            reachable,
            error: (!reachable).then(|| NO_TRANSPORT.into()),
        })
    }
}
