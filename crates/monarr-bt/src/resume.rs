use crate::metainfo::TorrentMetainfo;
use crate::policy::SwarmPolicy;
use crate::storage_io::Bitfield;
use chrono::{DateTime, Utc};
use monarr_core::{
    MonarrError, Result, TransferContentLayout, TransferFilePriority, TransferState,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use tracing::error;

/// On-disk schema version emitted into every compact torrent state JSON file.
pub const COMPACT_STATE_SCHEMA_VERSION: u32 = 1;

fn default_schema_version() -> u32 {
    COMPACT_STATE_SCHEMA_VERSION
}

#[derive(Serialize)]
struct CompactStateEnvelopeRef<'a> {
    schema_version: u32,
    #[serde(flatten)]
    state: &'a CompactTorrentState,
}

#[derive(Deserialize)]
struct CompactStateEnvelopeOwned {
    #[serde(default = "default_schema_version")]
    schema_version: u32,
    #[serde(flatten)]
    state: CompactTorrentState,
}

#[derive(Debug, Default)]
pub struct ResumeLoadReport {
    pub states: Vec<(TorrentMetainfo, CompactTorrentState)>,
    pub quarantined_paths: Vec<PathBuf>,
    pub recoverable_hashes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactTorrentState {
    pub info_hash: String,
    pub save_path: PathBuf,
    pub category: Option<String>,
    pub tags: Vec<String>,
    pub state: TransferState,
    #[serde(default)]
    pub verified_bitfield_hex: String,
    pub downloaded_bytes: u64,
    pub uploaded_bytes: u64,
    pub seed_time_secs: u64,
    pub tracker_status: Option<String>,
    pub added_at: DateTime<Utc>,
    pub completed_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub download_limit_bps: i64,
    #[serde(default)]
    pub upload_limit_bps: i64,
    #[serde(default)]
    pub completed_sent: bool,
    #[serde(default)]
    pub content_layout: TransferContentLayout,
    #[serde(default)]
    pub auto_tmm: bool,
    #[serde(default)]
    pub force_start: bool,
    #[serde(default)]
    pub sequential_download: bool,
    #[serde(default)]
    pub first_last_piece_prio: bool,
    #[serde(default)]
    pub super_seeding: bool,
    #[serde(default)]
    pub queue_position: u32,
    #[serde(default)]
    pub ratio_limit: Option<f64>,
    #[serde(default)]
    pub seeding_time_limit_mins: Option<i64>,
    #[serde(default)]
    pub inactive_seeding_time_limit_mins: Option<i64>,
    #[serde(default)]
    pub inactive_seeding_secs: u64,
    #[serde(default)]
    pub last_activity_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub file_priorities: Vec<TransferFilePriority>,
    #[serde(default)]
    pub start_paused_after_metadata: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metainfo_fallback: Option<TorrentMetainfo>,
}

#[derive(Debug, Clone, Deserialize)]
struct LegacyPersistedTorrent {
    metainfo: TorrentMetainfo,
    #[allow(dead_code)]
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
    #[serde(default)]
    download_limit_bps: i64,
    #[serde(default)]
    upload_limit_bps: i64,
}

pub fn state_dir(resume_dir: &Path) -> PathBuf {
    resume_dir.join("state")
}

/// Validate that `info_hash` is a strict 40-char (SHA-1 / v1) or 64-char (SHA-256 / v2)
/// hexadecimal string and return its lowercase normalized form. Rejects path traversal,
/// separators, or malformed hashes before any filesystem path join.
pub fn validate_info_hash_hex(info_hash: &str) -> Result<String> {
    let len = info_hash.len();
    if (len != 40 && len != 64) || !info_hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(MonarrError::Parse(format!(
            "invalid info_hash for storage path: expected 40 or 64 hex chars, got len={len}"
        )));
    }
    Ok(info_hash.to_ascii_lowercase())
}

pub fn state_file_path(resume_dir: &Path, info_hash: &str) -> PathBuf {
    state_dir(resume_dir).join(format!("{}.json", info_hash.to_ascii_lowercase()))
}

pub fn torrent_file_path(resume_dir: &Path, info_hash: &str) -> PathBuf {
    resume_dir
        .join("torrents")
        .join(format!("{}.torrent", info_hash.to_ascii_lowercase()))
}

fn checked_state_file_path(resume_dir: &Path, info_hash: &str) -> Result<PathBuf> {
    let hash = validate_info_hash_hex(info_hash)?;
    Ok(state_dir(resume_dir).join(format!("{hash}.json")))
}

fn checked_torrent_file_path(resume_dir: &Path, info_hash: &str) -> Result<PathBuf> {
    let hash = validate_info_hash_hex(info_hash)?;
    Ok(resume_dir.join("torrents").join(format!("{hash}.torrent")))
}

fn restrict_dir_perms(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn restrict_file_perms(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

pub(crate) fn create_dir_all_0700(path: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    restrict_dir_perms(path);
    Ok(())
}

/// Best-effort durable directory `fsync` so preceding atomic renames survive power loss.
pub(crate) fn sync_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let d = std::fs::File::open(dir)?;
        match d.sync_all() {
            Ok(()) => Ok(()),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::InvalidInput | std::io::ErrorKind::Unsupported
                ) =>
            {
                Ok(())
            }
            Err(e) => Err(e),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok(())
    }
}

fn unique_tmp_path(target: &Path) -> PathBuf {
    static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut os = target.as_os_str().to_os_string();
    os.push(format!(".{}.{seq}.tmp", std::process::id()));
    PathBuf::from(os)
}

/// Crash-atomic `0o600` file write using a unique `{target}.{pid}.{seq}.tmp` sibling,
/// `file.sync_data()`, atomic `rename`, and optional parent directory `fsync`.
pub(crate) fn write_file_atomic_0600_with_sync(
    target: &Path,
    data: &[u8],
    sync_parent_dir: bool,
) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = unique_tmp_path(target);
    let mut opts = std::fs::OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
        opts.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    }
    let write_res = (|| -> std::io::Result<()> {
        let mut file = opts.open(&tmp)?;
        file.write_all(data)?;
        file.sync_data()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    restrict_file_perms(&tmp);
    if let Err(e) = std::fs::rename(&tmp, target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    restrict_file_perms(target);
    if sync_parent_dir {
        if let Some(parent) = target.parent() {
            sync_dir(parent)?;
        }
    }
    Ok(())
}

pub(crate) fn write_file_atomic_0600(
    _tmp: &Path,
    target: &Path,
    data: &[u8],
) -> std::io::Result<()> {
    write_file_atomic_0600_with_sync(target, data, true)
}

fn quarantine_corrupt_file(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".corrupt");
    let dst = PathBuf::from(os);
    if let Err(e) = std::fs::rename(path, &dst) {
        error!(
            path = %path.display(),
            quarantine = %dst.display(),
            error = %e,
            "failed to rename corrupt resume file to quarantine path"
        );
    } else {
        restrict_file_perms(&dst);
        if let Some(parent) = dst.parent() {
            let _ = sync_dir(parent);
        }
    }
    dst
}

pub fn save_torrent_bytes(resume_dir: &Path, info_hash: &str, raw: &[u8]) -> Result<()> {
    let target = checked_torrent_file_path(resume_dir, info_hash)?;
    create_dir_all_0700(resume_dir)?;
    if let Some(parent) = target.parent() {
        create_dir_all_0700(parent)?;
    }
    write_file_atomic_0600_with_sync(&target, raw, true)?;
    Ok(())
}

pub fn save_compact_state(resume_dir: &Path, state: &CompactTorrentState) -> Result<()> {
    let hash = validate_info_hash_hex(&state.info_hash)?;
    let target = checked_state_file_path(resume_dir, &hash)?;
    create_dir_all_0700(resume_dir)?;
    if let Some(parent) = target.parent() {
        create_dir_all_0700(parent)?;
    }
    let trimmed;
    let to_write =
        if state.metainfo_fallback.is_some() && torrent_file_path(resume_dir, &hash).exists() {
            let mut c = state.clone();
            c.metainfo_fallback = None;
            trimmed = c;
            &trimmed
        } else {
            state
        };
    let envelope = CompactStateEnvelopeRef {
        schema_version: COMPACT_STATE_SCHEMA_VERSION,
        state: to_write,
    };
    let data =
        serde_json::to_vec_pretty(&envelope).map_err(|e| MonarrError::Internal(e.to_string()))?;
    write_file_atomic_0600_with_sync(&target, &data, true)?;
    Ok(())
}

pub fn delete_compact_state(resume_dir: &Path, info_hash: &str) {
    let Ok(hash) = validate_info_hash_hex(info_hash) else {
        return;
    };
    let _ = std::fs::remove_file(state_file_path(resume_dir, &hash));
    let _ = std::fs::remove_file(torrent_file_path(resume_dir, &hash));
}

/// Load all valid persisted torrent states, quarantining any corrupt `.json`/`.torrent`
/// files to `*.corrupt` instead of aborting startup for healthy torrents.
pub fn load_all_states_detailed(resume_dir: &Path) -> Result<ResumeLoadReport> {
    let mut loaded: BTreeMap<String, (TorrentMetainfo, CompactTorrentState)> = BTreeMap::new();
    let mut quarantined_paths = Vec::new();
    let mut recoverable_hashes = Vec::new();
    let dir = state_dir(resume_dir);
    if dir.exists() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let raw = match std::fs::read(&path) {
                Ok(b) => b,
                Err(e) => {
                    error!(
                        path = %path.display(),
                        error = %e,
                        "unreadable compact resume state; quarantining entry"
                    );
                    quarantined_paths.push(quarantine_corrupt_file(&path));
                    continue;
                }
            };
            let parsed = serde_json::from_slice::<CompactStateEnvelopeOwned>(&raw)
                .map_err(|e| format!("corrupt compact resume JSON: {e}"))
                .and_then(|env| {
                    if env.schema_version == 0 || env.schema_version > COMPACT_STATE_SCHEMA_VERSION
                    {
                        return Err(format!(
                            "unsupported compact resume schema_version {}",
                            env.schema_version
                        ));
                    }
                    let hash =
                        validate_info_hash_hex(&env.state.info_hash).map_err(|e| e.to_string())?;
                    Ok((hash, env.state))
                });
            let (hash, st) = match parsed {
                Ok(v) => v,
                Err(reason) => {
                    error!(
                        path = %path.display(),
                        error = %reason,
                        "corrupt compact resume state; quarantining to .corrupt"
                    );
                    quarantined_paths.push(quarantine_corrupt_file(&path));
                    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                        if let Ok(stem_hash) = validate_info_hash_hex(stem) {
                            let tpath = torrent_file_path(resume_dir, &stem_hash);
                            if tpath.exists() {
                                if let Ok(bytes) = std::fs::read(&tpath) {
                                    if TorrentMetainfo::from_bytes(&bytes).is_ok() {
                                        recoverable_hashes.push(stem_hash);
                                    }
                                }
                            }
                        }
                    }
                    continue;
                }
            };
            let tpath = torrent_file_path(resume_dir, &hash);
            let meta = if tpath.exists() {
                match std::fs::read(&tpath)
                    .map_err(|e| e.to_string())
                    .and_then(|bytes| {
                        TorrentMetainfo::from_bytes(&bytes).map_err(|e| e.to_string())
                    }) {
                    Ok(m) => m,
                    Err(reason) => {
                        error!(
                            path = %tpath.display(),
                            info_hash = %hash,
                            error = %reason,
                            "corrupt .torrent file; quarantining to .corrupt"
                        );
                        quarantined_paths.push(quarantine_corrupt_file(&tpath));
                        if let Some(ref fallback) = st.metainfo_fallback {
                            fallback.clone()
                        } else {
                            continue;
                        }
                    }
                }
            } else if let Some(ref fallback) = st.metainfo_fallback {
                fallback.clone()
            } else {
                continue;
            };
            loaded.insert(hash, (meta, st));
        }
    }

    let legacy_path = resume_dir.join("resume_state.json");
    if legacy_path.exists() {
        let legacy_parsed = std::fs::read(&legacy_path)
            .map_err(|e| format!("read failed: {e}"))
            .and_then(|raw| {
                serde_json::from_slice::<BTreeMap<String, LegacyPersistedTorrent>>(&raw)
                    .map_err(|e| format!("parse failed: {e}"))
            });
        match legacy_parsed {
            Ok(legacy) => {
                for (raw_hash, pt) in legacy {
                    let Ok(hash) = validate_info_hash_hex(&raw_hash) else {
                        continue;
                    };
                    if loaded.contains_key(&hash) {
                        continue;
                    }
                    let is_done = pt.state == TransferState::Seeding
                        || (pt.metainfo.total_size > 0
                            && pt.downloaded_bytes >= pt.metainfo.total_size);
                    let bf = if is_done {
                        Bitfield::full(pt.metainfo.total_piece_count())
                    } else {
                        Bitfield::new(pt.metainfo.total_piece_count())
                    };
                    let st = CompactTorrentState {
                        info_hash: hash.clone(),
                        save_path: pt.save_path,
                        category: pt.category,
                        tags: pt.tags,
                        state: pt.state,
                        verified_bitfield_hex: bf.to_hex(),
                        downloaded_bytes: pt.downloaded_bytes,
                        uploaded_bytes: pt.uploaded_bytes,
                        seed_time_secs: pt.seed_time_secs,
                        tracker_status: pt.tracker_status,
                        added_at: pt.added_at,
                        completed_at: pt.completed_at,
                        download_limit_bps: pt.download_limit_bps,
                        upload_limit_bps: pt.upload_limit_bps,
                        completed_sent: is_done,
                        content_layout: TransferContentLayout::Original,
                        auto_tmm: false,
                        force_start: false,
                        sequential_download: false,
                        first_last_piece_prio: false,
                        super_seeding: false,
                        queue_position: 0,
                        ratio_limit: None,
                        seeding_time_limit_mins: None,
                        inactive_seeding_time_limit_mins: None,
                        inactive_seeding_secs: 0,
                        last_activity_at: None,
                        file_priorities: Vec::new(),
                        start_paused_after_metadata: false,
                        metainfo_fallback: Some(pt.metainfo.clone()),
                    };
                    loaded.insert(hash, (pt.metainfo, st));
                }
            }
            Err(reason) => {
                error!(
                    path = %legacy_path.display(),
                    error = %reason,
                    "corrupt legacy bt resume state; quarantining to .corrupt"
                );
                quarantined_paths.push(quarantine_corrupt_file(&legacy_path));
            }
        }
    }

    Ok(ResumeLoadReport {
        states: loaded.into_values().collect(),
        quarantined_paths,
        recoverable_hashes,
    })
}

pub fn load_all_states(resume_dir: &Path) -> Result<Vec<(TorrentMetainfo, CompactTorrentState)>> {
    Ok(load_all_states_detailed(resume_dir)?.states)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bencode::BencodeValue;
    use tempfile::tempdir;

    #[test]
    fn compact_state_omits_metainfo_fallback_when_torrent_file_exists() {
        let dir = tempdir().unwrap();
        let mut info = BTreeMap::new();
        info.insert(b"name".to_vec(), BencodeValue::Bytes(b"big.iso".to_vec()));
        info.insert(b"length".to_vec(), BencodeValue::Int(1024 * 1024));
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16384));
        let pieces = vec![0xABu8; 64 * 20];
        info.insert(b"pieces".to_vec(), BencodeValue::Bytes(pieces));
        let mut root = BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(b"https://example.org/announce".to_vec()),
        );
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        let raw_torrent = BencodeValue::Dict(root).encode();
        let meta = TorrentMetainfo::from_bytes(&raw_torrent).unwrap();

        save_torrent_bytes(dir.path(), &meta.info_hash_v1_hex, &raw_torrent).unwrap();
        let st = CompactTorrentState {
            info_hash: meta.info_hash_v1_hex.clone(),
            save_path: dir.path().join("dl"),
            category: None,
            tags: vec![],
            state: TransferState::Downloading,
            verified_bitfield_hex: "00".repeat(8),
            downloaded_bytes: 0,
            uploaded_bytes: 0,
            seed_time_secs: 0,
            tracker_status: None,
            added_at: Utc::now(),
            completed_at: None,
            download_limit_bps: 0,
            upload_limit_bps: 0,
            completed_sent: false,
            content_layout: TransferContentLayout::Original,
            auto_tmm: false,
            force_start: false,
            sequential_download: false,
            first_last_piece_prio: false,
            super_seeding: false,
            queue_position: 1,
            ratio_limit: None,
            seeding_time_limit_mins: None,
            inactive_seeding_time_limit_mins: None,
            inactive_seeding_secs: 0,
            last_activity_at: None,
            file_priorities: Vec::new(),
            start_paused_after_metadata: false,
            metainfo_fallback: Some(meta.clone()),
        };
        save_compact_state(dir.path(), &st).unwrap();

        let state_raw =
            std::fs::read_to_string(state_file_path(dir.path(), &st.info_hash)).unwrap();
        assert!(
            !state_raw.contains("metainfo_fallback"),
            "state JSON should omit metainfo_fallback when .torrent exists"
        );
        assert!(state_raw.len() < 4096);

        let loaded = load_all_states(dir.path()).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].0.info_hash_v1_hex, meta.info_hash_v1_hex);
        assert_eq!(loaded[0].0.pieces_v1.len(), 64);
    }

    #[test]
    fn atomic_0600_saves_never_expose_looser_permissions_to_concurrent_audit() {
        let dir = tempdir().unwrap();
        let mut info = BTreeMap::new();
        info.insert(b"name".to_vec(), BencodeValue::Bytes(b"perm.iso".to_vec()));
        info.insert(b"length".to_vec(), BencodeValue::Int(262_144));
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16384));
        info.insert(
            b"pieces".to_vec(),
            BencodeValue::Bytes(vec![0x11u8; 16 * 20]),
        );
        let mut root = BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(b"https://example.org/announce?passkey=secret".to_vec()),
        );
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        let raw_torrent = BencodeValue::Dict(root).encode();
        let meta = TorrentMetainfo::from_bytes(&raw_torrent).unwrap();

        let st = CompactTorrentState {
            info_hash: meta.info_hash_v1_hex.clone(),
            save_path: dir.path().join("dl"),
            category: None,
            tags: vec![],
            state: TransferState::Downloading,
            verified_bitfield_hex: "00".repeat(2),
            downloaded_bytes: 0,
            uploaded_bytes: 0,
            seed_time_secs: 0,
            tracker_status: None,
            added_at: Utc::now(),
            completed_at: None,
            download_limit_bps: 0,
            upload_limit_bps: 0,
            completed_sent: false,
            content_layout: TransferContentLayout::Original,
            auto_tmm: false,
            force_start: false,
            sequential_download: false,
            first_last_piece_prio: false,
            super_seeding: false,
            queue_position: 0,
            ratio_limit: None,
            seeding_time_limit_mins: None,
            inactive_seeding_time_limit_mins: None,
            inactive_seeding_secs: 0,
            last_activity_at: None,
            file_priorities: Vec::new(),
            start_paused_after_metadata: false,
            metainfo_fallback: None,
        };

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_r = std::sync::Arc::clone(&stop);
        let audit_dir = dir.path().to_path_buf();
        let reader = std::thread::spawn(move || {
            while !stop_r.load(std::sync::atomic::Ordering::Relaxed) {
                assert!(
                    crate::telemetry::check_resume_file_permissions(&audit_dir),
                    "observed looser-than-0600/0700 file or directory during concurrent save"
                );
            }
        });

        for _ in 0..80 {
            save_torrent_bytes(dir.path(), &meta.info_hash_v1_hex, &raw_torrent).unwrap();
            save_compact_state(dir.path(), &st).unwrap();
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
        reader.join().unwrap();
        assert!(crate::telemetry::check_resume_file_permissions(dir.path()));
    }

    fn make_test_torrent(name: &str) -> (Vec<u8>, TorrentMetainfo) {
        let mut info = BTreeMap::new();
        info.insert(
            b"name".to_vec(),
            BencodeValue::Bytes(name.as_bytes().to_vec()),
        );
        info.insert(b"length".to_vec(), BencodeValue::Int(65_536));
        info.insert(b"piece length".to_vec(), BencodeValue::Int(16_384));
        info.insert(
            b"pieces".to_vec(),
            BencodeValue::Bytes(vec![0x22u8; 4 * 20]),
        );
        let mut root = BTreeMap::new();
        root.insert(
            b"announce".to_vec(),
            BencodeValue::Bytes(b"https://example.org/announce".to_vec()),
        );
        root.insert(b"info".to_vec(), BencodeValue::Dict(info));
        let raw = BencodeValue::Dict(root).encode();
        let meta = TorrentMetainfo::from_bytes(&raw).unwrap();
        (raw, meta)
    }

    fn make_compact_state(hash: &str, save_path: PathBuf) -> CompactTorrentState {
        CompactTorrentState {
            info_hash: hash.to_string(),
            save_path,
            category: None,
            tags: vec![],
            state: TransferState::Seeding,
            verified_bitfield_hex: "f0".to_string(),
            downloaded_bytes: 65_536,
            uploaded_bytes: 0,
            seed_time_secs: 0,
            tracker_status: None,
            added_at: Utc::now(),
            completed_at: None,
            download_limit_bps: 0,
            upload_limit_bps: 0,
            completed_sent: true,
            content_layout: TransferContentLayout::Original,
            auto_tmm: false,
            force_start: false,
            sequential_download: false,
            first_last_piece_prio: false,
            super_seeding: false,
            queue_position: 0,
            ratio_limit: None,
            seeding_time_limit_mins: None,
            inactive_seeding_time_limit_mins: None,
            inactive_seeding_secs: 0,
            last_activity_at: None,
            file_priorities: Vec::new(),
            start_paused_after_metadata: false,
            metainfo_fallback: None,
        }
    }

    #[test]
    fn corrupt_zero_byte_json_quarantines_one_and_loads_remaining_49() {
        let dir = tempdir().unwrap();
        let mut corrupt_hash = String::new();
        for i in 0..50usize {
            let (raw, meta) = make_test_torrent(&format!("release-{i:03}.iso"));
            save_torrent_bytes(dir.path(), &meta.info_hash_v1_hex, &raw).unwrap();
            let st = make_compact_state(&meta.info_hash_v1_hex, dir.path().join("dl"));
            save_compact_state(dir.path(), &st).unwrap();
            if i == 17 {
                corrupt_hash = meta.info_hash_v1_hex.clone();
            }
        }

        // Simulate power-loss 0-byte truncation on 1 of 50 compact resume files.
        let corrupt_path = state_file_path(dir.path(), &corrupt_hash);
        std::fs::write(&corrupt_path, b"").unwrap();

        let report = load_all_states_detailed(dir.path()).unwrap();
        assert_eq!(report.states.len(), 49, "must load the 49 healthy torrents");
        assert_eq!(
            report.quarantined_paths.len(),
            1,
            "must quarantine exactly 1 corrupt .json"
        );
        assert_eq!(report.recoverable_hashes, vec![corrupt_hash.clone()]);
        assert!(
            !corrupt_path.exists(),
            "corrupt .json should be moved aside"
        );
        let quarantined = PathBuf::from(format!("{}.corrupt", corrupt_path.display()));
        assert!(
            quarantined.exists(),
            "quarantined .json.corrupt file must exist"
        );

        // Subsequent boot loads the 49 healthy entries cleanly with zero quarantines.
        let report2 = load_all_states_detailed(dir.path()).unwrap();
        assert_eq!(report2.states.len(), 49);
        assert!(report2.quarantined_paths.is_empty());
    }

    #[test]
    fn concurrent_16_thread_save_compact_state_on_same_hash_has_zero_errors() {
        let dir = tempdir().unwrap();
        let (raw, meta) = make_test_torrent("concurrent.iso");
        save_torrent_bytes(dir.path(), &meta.info_hash_v1_hex, &raw).unwrap();

        let resume_dir = std::sync::Arc::new(dir.path().to_path_buf());
        let hash = std::sync::Arc::new(meta.info_hash_v1_hex.clone());
        let handles: Vec<_> = (0..16usize)
            .map(|tid| {
                let rdir = std::sync::Arc::clone(&resume_dir);
                let h = std::sync::Arc::clone(&hash);
                std::thread::spawn(move || {
                    for iter in 0..8u64 {
                        let mut st = make_compact_state(&h, rdir.join("dl"));
                        st.uploaded_bytes = (tid as u64) * 1000 + iter;
                        save_compact_state(&rdir, &st).unwrap();
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        let target = state_file_path(dir.path(), &meta.info_hash_v1_hex);
        let raw_json = std::fs::read_to_string(&target).unwrap();
        assert!(
            raw_json.contains("\"schema_version\": 1"),
            "saved state must include schema_version: {raw_json}"
        );
        let loaded = load_all_states(dir.path()).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].0.info_hash_v1_hex, meta.info_hash_v1_hex);

        // No leftover .tmp files in state/.
        let leftover_tmps = std::fs::read_dir(state_dir(dir.path()))
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("tmp"))
            .count();
        assert_eq!(leftover_tmps, 0);
    }

    #[test]
    fn info_hash_traversal_and_malformed_hashes_are_rejected() {
        let dir = tempdir().unwrap();
        let sentinel = dir.path().join("sentinel.txt");
        std::fs::write(&sentinel, b"keep").unwrap();

        for bad in [
            "../../etc/passwd",
            "../sentinel",
            "",
            "deadbeef",
            "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz",
            "0123456789abcdef0123456789abcdef0123456/",
        ] {
            assert!(
                validate_info_hash_hex(bad).is_err(),
                "expected rejection for '{bad}'"
            );
            assert!(save_torrent_bytes(dir.path(), bad, b"d1:ai1ee").is_err());
            let st = make_compact_state(bad, dir.path().join("dl"));
            assert!(save_compact_state(dir.path(), &st).is_err());
            delete_compact_state(dir.path(), bad);
        }

        // Valid 40-char and 64-char hex hashes succeed.
        assert_eq!(
            validate_info_hash_hex("0123456789ABCDEF0123456789abcdef01234567").unwrap(),
            "0123456789abcdef0123456789abcdef01234567"
        );
        assert_eq!(
            validate_info_hash_hex(&"ab".repeat(32)).unwrap(),
            "ab".repeat(32)
        );
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"keep");
    }

    #[test]
    fn legacy_json_without_schema_version_loads_and_future_version_quarantines() {
        let dir = tempdir().unwrap();
        let (raw1, meta1) = make_test_torrent("legacy-v0.iso");
        let (raw2, meta2) = make_test_torrent("future-v99.iso");
        save_torrent_bytes(dir.path(), &meta1.info_hash_v1_hex, &raw1).unwrap();
        save_torrent_bytes(dir.path(), &meta2.info_hash_v1_hex, &raw2).unwrap();

        let st1 = make_compact_state(&meta1.info_hash_v1_hex, dir.path().join("dl"));
        let st2 = make_compact_state(&meta2.info_hash_v1_hex, dir.path().join("dl"));
        create_dir_all_0700(&state_dir(dir.path())).unwrap();
        // Legacy JSON with no schema_version field at all.
        let legacy_json = serde_json::to_vec_pretty(&st1).unwrap();
        std::fs::write(
            state_file_path(dir.path(), &meta1.info_hash_v1_hex),
            legacy_json,
        )
        .unwrap();

        // Future unsupported schema_version = 99.
        let mut future_val = serde_json::to_value(&st2).unwrap();
        future_val
            .as_object_mut()
            .unwrap()
            .insert("schema_version".into(), serde_json::json!(99));
        std::fs::write(
            state_file_path(dir.path(), &meta2.info_hash_v1_hex),
            serde_json::to_vec_pretty(&future_val).unwrap(),
        )
        .unwrap();

        let report = load_all_states_detailed(dir.path()).unwrap();
        assert_eq!(report.states.len(), 1);
        assert_eq!(report.states[0].0.info_hash_v1_hex, meta1.info_hash_v1_hex);
        assert_eq!(report.quarantined_paths.len(), 1);
    }
}
