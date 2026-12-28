//! Storage observations are descriptive. Never use available space or a
//! filesystem type as evidence that a transfer or a restore point may go.
use super::*;

#[cfg(any(target_os = "linux", test))]
fn has_zfs(mounts: &str, devices: &HashSet<(u32, u32)>) -> bool {
    mounts.lines().any(|line| {
        let Some((left, right)) = line.split_once(" - ") else {
            return false;
        };
        if right.split_ascii_whitespace().next() != Some("zfs") {
            return false;
        }
        let Some((major, minor)) = left
            .split_ascii_whitespace()
            .nth(2)
            .and_then(|dev| dev.split_once(':'))
        else {
            return false;
        };
        match (major.parse(), minor.parse()) {
            (Ok(a), Ok(b)) => devices.contains(&(a, b)),
            _ => false,
        }
    })
}

#[cfg(target_os = "linux")]
fn library_zfs(samples: &HashMap<u64, (String, u64)>) -> Option<bool> {
    let devices = samples
        .keys()
        .map(|&dev| (rustix::fs::major(dev), rustix::fs::minor(dev)))
        .collect();
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    (!mounts.is_empty() && !samples.is_empty()).then(|| has_zfs(&mounts, &devices))
}
#[cfg(not(target_os = "linux"))]
fn library_zfs(_samples: &HashMap<u64, (String, u64)>) -> Option<bool> {
    None
}

// Distinct ZFS filesystems can draw on the same pool. Never sum their
// available bytes, or fall back to an ancestor after a mount disappears.
#[cfg(unix)]
fn available(samples: &HashMap<u64, (String, u64)>) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    if samples.len() != 1 {
        return None;
    }
    let (&dev, (path, ino)) = samples.iter().next()?;
    let path = Path::new(path);
    let same = || {
        path.symlink_metadata()
            .is_ok_and(|s| s.is_file() && s.dev() == dev && s.ino() == *ino)
    };
    if !path.is_absolute() || !same() {
        return None;
    }
    let info = monarr_storage::StorageEngine::disk_space(path);
    (info.accessible && info.total_space_bytes > 0 && same()).then_some(info.free_space_bytes)
}
#[cfg(not(unix))]
fn available(_samples: &HashMap<u64, (String, u64)>) -> Option<u64> {
    None
}

impl MonarrRuntime {
    pub(in crate::runtime::library_storage) async fn observed_library_space(
        videos: &[Video],
    ) -> (Option<u64>, Option<bool>) {
        let mut samples = HashMap::new();
        for v in videos
            .iter()
            .filter(|v| v.counted && v.inode.0 != 0 && v.inode.1 != 0)
        {
            samples
                .entry(v.inode.0)
                .or_insert_with(|| (v.path.clone(), v.inode.1));
        }
        tokio::task::spawn_blocking(move || (available(&samples), library_zfs(&samples)))
            .await
            .unwrap_or_default()
    }
    pub(super) async fn replacement_space(&self, videos: &[Video]) -> Value {
        let (free, zfs) = Self::observed_library_space(videos).await;
        let mut report = self.guardian.replacement_removal_totals().await.unwrap_or_else(|_|json!({"physical_reclaimed_bytes":null,"logical_removed_bytes":null,"files":null}));
        report["available_bytes"] = json!(free);
        report["zfs"] = json!(zfs);
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_media_mounts_count_for_zfs() {
        let mounts="23 1 0:37 /Public /data rw - zfs pool/media rw\n24 1 0:38 / /config rw - ext4 /dev/a rw";
        assert!(has_zfs(mounts, &HashSet::from([(0, 37)])));
        assert!(!has_zfs(mounts, &HashSet::from([(0, 38)])));
        assert!(!has_zfs(
            "23 1 0:37 / /zfs rw - ext4 /dev/zfs rw",
            &HashSet::from([(0, 37)])
        ));
    }

    #[cfg(unix)]
    #[test]
    fn available_space_requires_one_current_device() {
        use std::os::unix::fs::MetadataExt;
        let file = tempfile::NamedTempFile::new().unwrap();
        let stat = file.as_file().metadata().unwrap();
        let mut samples = HashMap::from([(
            stat.dev(),
            (file.path().to_str().unwrap().to_owned(), stat.ino()),
        )]);
        assert!(available(&samples).is_some());
        samples.insert(stat.dev() + 1, ("missing".into(), 1));
        assert_eq!(available(&samples), None);
        samples.remove(&(stat.dev() + 1));
        drop(file);
        assert_eq!(available(&samples), None);
    }
}
