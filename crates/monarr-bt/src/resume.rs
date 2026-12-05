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

pub fn state_file_path(resume_dir: &Path, info_hash: &str) -> PathBuf {
    state_dir(resume_dir).join(format!("{}.json", info_hash.to_ascii_lowercase()))
}

pub fn torrent_file_path(resume_dir: &Path, info_hash: &str) -> PathBuf {
    resume_dir
        .join("torrents")
        .join(format!("{}.torrent", info_hash.to_ascii_lowercase()))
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

pub(crate) fn write_file_atomic_0600(
    tmp: &Path,
    target: &Path,
    data: &[u8],
) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(tmp)?;
    file.write_all(data)?;
    file.flush()?;
    drop(file);
    restrict_file_perms(tmp);
    std::fs::rename(tmp, target)?;
    restrict_file_perms(target);
    Ok(())
}

pub fn save_torrent_bytes(resume_dir: &Path, info_hash: &str, raw: &[u8]) -> Result<()> {
    create_dir_all_0700(resume_dir)?;
    let target = torrent_file_path(resume_dir, info_hash);
    if let Some(parent) = target.parent() {
        create_dir_all_0700(parent)?;
    }
    let tmp = target.with_extension("torrent.tmp");
    write_file_atomic_0600(&tmp, &target, raw)?;
    Ok(())
}

pub fn save_compact_state(resume_dir: &Path, state: &CompactTorrentState) -> Result<()> {
    create_dir_all_0700(resume_dir)?;
    let target = state_file_path(resume_dir, &state.info_hash);
    if let Some(parent) = target.parent() {
        create_dir_all_0700(parent)?;
    }
    let trimmed;
    let to_write = if state.metainfo_fallback.is_some()
        && torrent_file_path(resume_dir, &state.info_hash.to_ascii_lowercase()).exists()
    {
        let mut c = state.clone();
        c.metainfo_fallback = None;
        trimmed = c;
        &trimmed
    } else {
        state
    };
    let data =
        serde_json::to_vec_pretty(to_write).map_err(|e| MonarrError::Internal(e.to_string()))?;
    let tmp = target.with_extension("json.tmp");
    write_file_atomic_0600(&tmp, &target, &data)?;
    Ok(())
}

pub fn delete_compact_state(resume_dir: &Path, info_hash: &str) {
    let _ = std::fs::remove_file(state_file_path(resume_dir, info_hash));
    let _ = std::fs::remove_file(torrent_file_path(resume_dir, info_hash));
}

pub fn load_all_states(resume_dir: &Path) -> Result<Vec<(TorrentMetainfo, CompactTorrentState)>> {
    let mut loaded: BTreeMap<String, (TorrentMetainfo, CompactTorrentState)> = BTreeMap::new();
    let dir = state_dir(resume_dir);
    if dir.exists() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let raw = std::fs::read_to_string(&path)?;
            let st: CompactTorrentState = serde_json::from_str(&raw).map_err(|e| {
                MonarrError::Parse(format!("corrupt compact resume '{}': {e}", path.display()))
            })?;
            let hash = st.info_hash.to_ascii_lowercase();
            let tpath = torrent_file_path(resume_dir, &hash);
            let meta = if tpath.exists() {
                let bytes = std::fs::read(&tpath)?;
                TorrentMetainfo::from_bytes(&bytes)?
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
        let raw = std::fs::read_to_string(&legacy_path)?;
        let legacy: BTreeMap<String, LegacyPersistedTorrent> = serde_json::from_str(&raw)
            .map_err(|e| MonarrError::Parse(format!("corrupt legacy bt resume state: {e}")))?;
        for (raw_hash, pt) in legacy {
            let hash = raw_hash.to_ascii_lowercase();
            if loaded.contains_key(&hash) {
                continue;
            }
            let is_done = pt.state == TransferState::Seeding
                || (pt.metainfo.total_size > 0 && pt.downloaded_bytes >= pt.metainfo.total_size);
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

    Ok(loaded.into_values().collect())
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
}
