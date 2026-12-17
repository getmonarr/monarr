//! Commands for one already-owned Usenet job. Every edit echoes the generation
//! from the operator's last inspection. Remote IDs are local to one instance.
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UsenetJobEdit {
    pub generation: DateTime<Utc>,
    #[serde(default)]
    pub remote_id: Option<String>,
    pub operation: UsenetJobOperation,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum UsenetJobOperation {
    Schedule {
        priority: i32,
        resume_at: Option<DateTime<Utc>>,
    },
    Priority {
        value: i32,
    },
    Category {
        value: String,
    },
    Move {
        position: QueueEdge,
    },
    MoveFile {
        file_id: String,
        position: QueueEdge,
    },
    PauseFile {
        file_id: String,
    },
    ResumeFile {
        file_id: String,
    },
    Pause,
    Resume,
    /// One guarded retry of an already downloaded, failed unpack.
    RetryProcessing,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueEdge {
    Top,
    Bottom,
}

use crate::{MonarrError, Result};
use std::path::{Path, PathBuf};

/// The configured root and the physical directory first seen for this job.
/// Retain this even after the remote server discards its history.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueueMount {
    root: PathBuf,
    resolved: PathBuf,
    #[cfg(unix)]
    device: u64,
    #[cfg(unix)]
    inode: u64,
}

impl QueueMount {
    fn changed() -> MonarrError {
        MonarrError::Storage("external completion mount missing or changed".into())
    }

    pub fn capture(root: &Path) -> Result<Self> {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::symlink_metadata(root)?;
        if !root.is_absolute() || !meta.is_dir() || meta.is_symlink() {
            return Err(Self::changed());
        }
        let resolved = root.canonicalize()?;
        #[cfg(unix)]
        {
            let after = resolved.metadata()?;
            if (meta.dev(), meta.ino()) != (after.dev(), after.ino()) {
                return Err(Self::changed());
            }
        }
        Ok(Self {
            root: root.to_owned(),
            resolved,
            #[cfg(unix)]
            device: meta.dev(),
            #[cfg(unix)]
            inode: meta.ino(),
        })
    }

    pub fn verify(&self, dir: &Path) -> Result<()> {
        let relative = dir.strip_prefix(&self.root).map_err(|_| Self::changed())?;
        if relative.as_os_str().is_empty()
            || relative
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
            || self.resolved.join(relative) != dir.canonicalize()?
            || Self::capture(&self.root)? != *self
        {
            return Err(Self::changed());
        }
        Ok(())
    }
}
