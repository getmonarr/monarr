use monarr_core::{MonarrError, Result};
use monarr_kernel::validate_hls_segment_name;
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Per-channel sliding-window HLS disk cap (`20 MiB`).
pub const MAX_CHANNEL_HLS_BYTES: u64 = 20 * 1024 * 1024;

/// Sanitize a channel ID into a safe single directory component.
pub fn safe_hls_channel_dir_name(channel_id: &str) -> String {
    let cleaned: String = channel_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "channel".to_string()
    } else {
        cleaned
    }
}

/// Directory handle for a live sliding-window HLS channel under
/// `<data_dir>/cache/livetv-hls/<channel_id>/<profile_id>/` (keyed per channel+profile so
/// concurrent profiles never clobber or delete each other's segments). Automatically unlinks on drop.
#[derive(Debug)]
pub struct LiveHlsDir {
    dir: PathBuf,
}

impl LiveHlsDir {
    pub fn create(data_dir: &Path, channel_id: &str) -> Result<Self> {
        let dir = hls_dir_for_channel(data_dir, channel_id);
        std::fs::create_dir_all(&dir).map_err(|e| {
            MonarrError::Storage(format!(
                "failed creating live HLS dir '{}': {e}",
                dir.display()
            ))
        })?;
        Ok(Self { dir })
    }

    pub fn create_for_profile(data_dir: &Path, channel_id: &str, profile_id: &str) -> Result<Self> {
        let dir = hls_dir_for_channel_profile(data_dir, channel_id, profile_id);
        std::fs::create_dir_all(&dir).map_err(|e| {
            MonarrError::Storage(format!(
                "failed creating live HLS dir '{}': {e}",
                dir.display()
            ))
        })?;
        Ok(Self { dir })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn playlist_path(&self) -> PathBuf {
        self.dir.join("index.m3u8")
    }

    /// Enforce `<=20 MiB` disk cap inside this channel's HLS directory by pruning oldest segments.
    pub fn enforce_quota(&self) -> usize {
        enforce_hls_dir_quota(&self.dir, MAX_CHANNEL_HLS_BYTES)
    }

    /// Snapshot current `.ts`/`.m4s` segment file sizes inside this directory for 1 Hz delta telemetry.
    pub fn sample_segment_sizes(&self) -> HashMap<OsString, u64> {
        sample_hls_dir_sizes(&self.dir)
    }
}

pub fn sample_hls_dir_sizes(dir: &Path) -> HashMap<OsString, u64> {
    let mut map = HashMap::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return map;
    };
    for ent in entries.flatten() {
        let p = ent.path();
        if p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| matches!(e, "ts" | "m4s"))
        {
            if let Ok(m) = ent.metadata() {
                map.insert(ent.file_name(), m.len());
            }
        }
    }
    map
}

impl Drop for LiveHlsDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub fn hls_dir_for_channel(data_dir: &Path, channel_id: &str) -> PathBuf {
    data_dir
        .join("cache")
        .join("livetv-hls")
        .join(safe_hls_channel_dir_name(channel_id))
}

pub fn hls_dir_for_channel_profile(data_dir: &Path, channel_id: &str, profile_id: &str) -> PathBuf {
    hls_dir_for_channel(data_dir, channel_id).join(safe_hls_channel_dir_name(profile_id))
}

/// Read an HLS playlist or segment file after strictly validating the segment filename
/// via `monarr_kernel::validate_hls_segment_name`.
pub async fn read_live_hls_segment(
    data_dir: &Path,
    channel_id: &str,
    segment_name: &str,
) -> Result<(Vec<u8>, &'static str)> {
    read_live_hls_segment_for_profile(data_dir, channel_id, None, segment_name).await
}

pub async fn read_live_hls_segment_for_profile(
    data_dir: &Path,
    channel_id: &str,
    profile_id: Option<&str>,
    segment_name: &str,
) -> Result<(Vec<u8>, &'static str)> {
    let valid_name = validate_hls_segment_name(segment_name)?;
    let path = if let Some(pid) = profile_id {
        hls_dir_for_channel_profile(data_dir, channel_id, pid).join(valid_name)
    } else {
        hls_dir_for_channel(data_dir, channel_id).join(valid_name)
    };
    let bytes = tokio::fs::read(&path).await.map_err(|_| {
        MonarrError::NotFound(format!(
            "live HLS segment '{valid_name}' not found for channel '{channel_id}'"
        ))
    })?;
    let ct = if valid_name.ends_with(".m3u8") {
        "application/vnd.apple.mpegurl"
    } else if valid_name.ends_with(".m4s") {
        "video/iso.segment"
    } else {
        "video/mp2t"
    };
    Ok((bytes, ct))
}

/// Remove any orphaned HLS directories under `<data_dir>/cache/livetv-hls` not in `active_channel_ids`.
pub fn cleanup_orphan_hls_dirs(data_dir: &Path, active_channel_ids: &[String]) -> usize {
    let root = data_dir.join("cache").join("livetv-hls");
    let Ok(entries) = std::fs::read_dir(&root) else {
        return 0;
    };
    let active_safe: std::collections::HashSet<String> = active_channel_ids
        .iter()
        .map(|id| safe_hls_channel_dir_name(id))
        .collect();
    let mut removed = 0usize;
    for ent in entries.flatten() {
        let path = ent.path();
        if !path.is_dir() {
            continue;
        }
        let name = ent.file_name().to_string_lossy().to_string();
        if !active_safe.contains(&name) && std::fs::remove_dir_all(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

pub fn enforce_hls_dir_quota(dir: &Path, max_bytes: u64) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut segs: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    let mut total = 0u64;
    for ent in entries.flatten() {
        let p = ent.path();
        if p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| matches!(e, "ts" | "m4s"))
        {
            if let Ok(m) = ent.metadata() {
                let sz = m.len();
                let mt = m.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                total = total.saturating_add(sz);
                segs.push((p, sz, mt));
            }
        }
    }
    if total <= max_bytes {
        return 0;
    }
    segs.sort_by_key(|(_, _, mt)| *mt);
    let mut removed = 0usize;
    for (p, sz, _) in segs {
        if total <= max_bytes {
            break;
        }
        if std::fs::remove_file(&p).is_ok() {
            total = total.saturating_sub(sz);
            removed += 1;
        }
    }
    removed
}
