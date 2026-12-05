use crate::memory::ContainerMemoryBudget;
use monarr_core::{MonarrError, Result};
use serde::Serialize;
use std::sync::Arc;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionTier {
    Heavy,
    Medium,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionKind {
    Ffmpeg,
    Ytdlp,
    SubtitleOcrOrTranscode,
    OverlayRender,
    TorrentVerify,
    ImageDecode,
    DiskProbe,
    Argon2Kdf,
    PolicySync,
    InodeWalk,
    DbMaintenance,
    LiveTvEpgImport,
}

impl AdmissionKind {
    pub fn tier(&self) -> AdmissionTier {
        match self {
            Self::Ffmpeg | Self::Ytdlp | Self::SubtitleOcrOrTranscode => AdmissionTier::Heavy,
            Self::OverlayRender
            | Self::TorrentVerify
            | Self::ImageDecode
            | Self::DiskProbe
            | Self::Argon2Kdf
            | Self::PolicySync
            | Self::InodeWalk
            | Self::DbMaintenance
            | Self::LiveTvEpgImport => AdmissionTier::Medium,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AdmissionSnapshot {
    pub heavy_available: usize,
    pub medium_available: usize,
    pub ffmpeg_available: usize,
    pub overlay_render_available: usize,
    pub torrent_verify_available: usize,
    pub image_decode_available: usize,
    pub subtitle_transcode_available: usize,
    pub disk_probe_available: usize,
    pub inode_walk_available: usize,
    pub db_maintenance_available: usize,
    pub livetv_epg_import_available: usize,
}

#[derive(Debug)]
pub struct AdmissionPermit {
    _tier_permit: OwnedSemaphorePermit,
    _kind_permit: Option<OwnedSemaphorePermit>,
}

/// Two-tier process-wide memory admission controller preventing concurrent heavy/medium bursts
/// (`ffmpeg`, `yt-dlp`, `alass`, `kometa` poster rendering, `argon2id`, `.torrent` verification,
/// `ffprobe` backfill) from exceeding the 256 MiB container ceiling.
#[derive(Clone)]
pub struct SharedAdmissionController {
    inner: Arc<SharedAdmissionInner>,
}

struct SharedAdmissionInner {
    heavy: Arc<Semaphore>,
    medium: Arc<Semaphore>,
    ffmpeg: Arc<Semaphore>,
    overlay_render: Arc<Semaphore>,
    torrent_verify: Arc<Semaphore>,
    image_decode: Arc<Semaphore>,
    subtitle_transcode: Arc<Semaphore>,
    disk_probe: Arc<Semaphore>,
    inode_walk: Arc<Semaphore>,
    db_maintenance: Arc<Semaphore>,
    livetv_epg_import: Arc<Semaphore>,
}

impl SharedAdmissionController {
    pub fn new(budget: &ContainerMemoryBudget) -> Self {
        let heavy_permits = budget.heavy_slot_permits.max(1);
        let medium_permits = budget.medium_slot_permits.max(1);
        Self {
            inner: Arc::new(SharedAdmissionInner {
                heavy: Arc::new(Semaphore::new(heavy_permits)),
                medium: Arc::new(Semaphore::new(medium_permits)),
                ffmpeg: Arc::new(Semaphore::new(1)),
                overlay_render: Arc::new(Semaphore::new(1)),
                torrent_verify: Arc::new(Semaphore::new(medium_permits)),
                image_decode: Arc::new(Semaphore::new(medium_permits)),
                subtitle_transcode: Arc::new(Semaphore::new(1)),
                disk_probe: Arc::new(Semaphore::new(2)),
                inode_walk: Arc::new(Semaphore::new(1)),
                db_maintenance: Arc::new(Semaphore::new(1)),
                livetv_epg_import: Arc::new(Semaphore::new(1)),
            }),
        }
    }

    pub fn detect() -> Self {
        Self::new(&ContainerMemoryBudget::detect())
    }

    pub fn heavy_semaphore(&self) -> Arc<Semaphore> {
        Arc::clone(&self.inner.heavy)
    }

    pub fn medium_semaphore(&self) -> Arc<Semaphore> {
        Arc::clone(&self.inner.medium)
    }

    pub async fn acquire_heavy(&self) -> Result<AdmissionPermit> {
        let tier = Arc::clone(&self.inner.heavy)
            .acquire_owned()
            .await
            .map_err(|_| MonarrError::Internal("heavy admission semaphore closed".into()))?;
        Ok(AdmissionPermit {
            _tier_permit: tier,
            _kind_permit: None,
        })
    }

    pub async fn acquire_medium(&self) -> Result<AdmissionPermit> {
        let tier = Arc::clone(&self.inner.medium)
            .acquire_owned()
            .await
            .map_err(|_| MonarrError::Internal("medium admission semaphore closed".into()))?;
        Ok(AdmissionPermit {
            _tier_permit: tier,
            _kind_permit: None,
        })
    }

    pub async fn acquire(&self, kind: AdmissionKind) -> Result<AdmissionPermit> {
        let kind_sem = self.kind_semaphore(kind);
        let kind_permit =
            match kind_sem {
                Some(sem) => Some(sem.acquire_owned().await.map_err(|_| {
                    MonarrError::Internal("kind admission semaphore closed".into())
                })?),
                None => None,
            };
        let tier_sem = match kind.tier() {
            AdmissionTier::Heavy => Arc::clone(&self.inner.heavy),
            AdmissionTier::Medium => Arc::clone(&self.inner.medium),
        };
        let tier_permit = tier_sem
            .acquire_owned()
            .await
            .map_err(|_| MonarrError::Internal("tier admission semaphore closed".into()))?;
        Ok(AdmissionPermit {
            _tier_permit: tier_permit,
            _kind_permit: kind_permit,
        })
    }

    pub fn try_acquire(&self, kind: AdmissionKind) -> Option<AdmissionPermit> {
        let kind_permit = match self.kind_semaphore(kind) {
            Some(sem) => Some(sem.try_acquire_owned().ok()?),
            None => None,
        };
        let tier_sem = match kind.tier() {
            AdmissionTier::Heavy => Arc::clone(&self.inner.heavy),
            AdmissionTier::Medium => Arc::clone(&self.inner.medium),
        };
        let tier_permit = tier_sem.try_acquire_owned().ok()?;
        Some(AdmissionPermit {
            _tier_permit: tier_permit,
            _kind_permit: kind_permit,
        })
    }

    pub async fn acquire_ffmpeg(&self) -> Result<AdmissionPermit> {
        self.acquire(AdmissionKind::Ffmpeg).await
    }

    pub async fn acquire_overlay_render(&self) -> Result<AdmissionPermit> {
        self.acquire(AdmissionKind::OverlayRender).await
    }

    pub async fn acquire_torrent_verify(&self) -> Result<AdmissionPermit> {
        self.acquire(AdmissionKind::TorrentVerify).await
    }

    pub async fn acquire_image_decode(&self) -> Result<AdmissionPermit> {
        self.acquire(AdmissionKind::ImageDecode).await
    }

    pub async fn acquire_subtitle_transcode(&self) -> Result<AdmissionPermit> {
        self.acquire(AdmissionKind::SubtitleOcrOrTranscode).await
    }

    pub async fn acquire_disk_probe(&self) -> Result<AdmissionPermit> {
        self.acquire(AdmissionKind::DiskProbe).await
    }

    pub async fn acquire_livetv_epg_import(&self) -> Result<AdmissionPermit> {
        self.acquire(AdmissionKind::LiveTvEpgImport).await
    }

    pub fn snapshot(&self) -> AdmissionSnapshot {
        AdmissionSnapshot {
            heavy_available: self.inner.heavy.available_permits(),
            medium_available: self.inner.medium.available_permits(),
            ffmpeg_available: self.inner.ffmpeg.available_permits(),
            overlay_render_available: self.inner.overlay_render.available_permits(),
            torrent_verify_available: self.inner.torrent_verify.available_permits(),
            image_decode_available: self.inner.image_decode.available_permits(),
            subtitle_transcode_available: self.inner.subtitle_transcode.available_permits(),
            disk_probe_available: self.inner.disk_probe.available_permits(),
            inode_walk_available: self.inner.inode_walk.available_permits(),
            db_maintenance_available: self.inner.db_maintenance.available_permits(),
            livetv_epg_import_available: self.inner.livetv_epg_import.available_permits(),
        }
    }

    fn kind_semaphore(&self, kind: AdmissionKind) -> Option<Arc<Semaphore>> {
        match kind {
            AdmissionKind::Ffmpeg => Some(Arc::clone(&self.inner.ffmpeg)),
            AdmissionKind::OverlayRender => Some(Arc::clone(&self.inner.overlay_render)),
            AdmissionKind::TorrentVerify => Some(Arc::clone(&self.inner.torrent_verify)),
            AdmissionKind::ImageDecode => Some(Arc::clone(&self.inner.image_decode)),
            AdmissionKind::SubtitleOcrOrTranscode => {
                Some(Arc::clone(&self.inner.subtitle_transcode))
            }
            AdmissionKind::DiskProbe => Some(Arc::clone(&self.inner.disk_probe)),
            AdmissionKind::InodeWalk => Some(Arc::clone(&self.inner.inode_walk)),
            AdmissionKind::DbMaintenance => Some(Arc::clone(&self.inner.db_maintenance)),
            AdmissionKind::LiveTvEpgImport => Some(Arc::clone(&self.inner.livetv_epg_import)),
            AdmissionKind::Ytdlp | AdmissionKind::Argon2Kdf | AdmissionKind::PolicySync => None,
        }
    }
}

impl Default for SharedAdmissionController {
    fn default() -> Self {
        Self::detect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MIB;

    #[tokio::test]
    async fn two_tier_admission_enforces_256m_mutual_exclusion() {
        let ctrl = SharedAdmissionController::new(&ContainerMemoryBudget::from_cgroup_limit(Some(
            256 * MIB,
        )));
        let snap0 = ctrl.snapshot();
        assert_eq!(snap0.heavy_available, 1);
        assert_eq!(snap0.medium_available, 1);

        let p_heavy = ctrl.try_acquire(AdmissionKind::Ffmpeg).unwrap();
        assert!(ctrl.try_acquire(AdmissionKind::Ytdlp).is_none());

        let p_med = ctrl.try_acquire(AdmissionKind::OverlayRender).unwrap();
        assert!(ctrl.try_acquire(AdmissionKind::TorrentVerify).is_none());

        drop(p_heavy);
        drop(p_med);
        assert!(ctrl.try_acquire(AdmissionKind::TorrentVerify).is_some());

        // LiveTvEpgImport uses MediumSlot and is mutually exclusive with Argon2Kdf & OverlayRender.
        let p_epg = ctrl.try_acquire(AdmissionKind::LiveTvEpgImport).unwrap();
        assert!(ctrl.try_acquire(AdmissionKind::Argon2Kdf).is_none());
        assert!(ctrl.try_acquire(AdmissionKind::OverlayRender).is_none());
        drop(p_epg);
        assert!(ctrl.try_acquire(AdmissionKind::Argon2Kdf).is_some());
    }
}
