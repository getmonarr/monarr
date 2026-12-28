use super::*;
use monarr_core::CatalogItem;
use monarr_db::MediaFileEntry;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, PartialEq, Eq)]
pub(super) enum SubtitlesSyncTarget {
    TrackId {
        track_id: String,
        audio_stream_index: Option<u32>,
    },
    Paths {
        video_path: PathBuf,
        sidecar_path: PathBuf,
        audio_stream_index: Option<u32>,
    },
}

pub(super) fn parse_subtitles_sync_request(req: &Value) -> Result<SubtitlesSyncTarget> {
    let audio_stream_index = match req.get("audio_stream_index") {
        Some(value) if !value.is_null() => Some(
            value
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .ok_or_else(|| MonarrError::Parse("invalid audio_stream_index".into()))?,
        ),
        _ => None,
    };

    let has_video = req.get("video_path").is_some_and(|v| !v.is_null());
    let has_sidecar = req.get("sidecar_path").is_some_and(|v| !v.is_null());

    if let Some(raw_track_id) = req.get("track_id").filter(|v| !v.is_null()) {
        if has_video || has_sidecar {
            return Err(MonarrError::Parse(
                "cannot mix 'track_id' with 'video_path' or 'sidecar_path'".into(),
            ));
        }
        let track_id = raw_track_id
            .as_str()
            .ok_or_else(|| MonarrError::Parse("invalid 'track_id'".into()))?;
        let trimmed = track_id.trim();
        if trimmed.is_empty() || trimmed != track_id {
            return Err(MonarrError::Parse(
                "'track_id' must be a non-empty string without leading/trailing whitespace".into(),
            ));
        }
        if let Some(dry_run) = req.get("dry_run").filter(|v| !v.is_null()) {
            match dry_run.as_bool() {
                Some(true) => {
                    return Err(MonarrError::Policy(
                        "dry_run is not supported for track_id subtitles_sync".into(),
                    ));
                }
                Some(false) => {}
                None => return Err(MonarrError::Parse("invalid 'dry_run'".into())),
            }
        }
        return Ok(SubtitlesSyncTarget::TrackId {
            track_id: trimmed.to_string(),
            audio_stream_index,
        });
    }

    let video_path = req
        .get("video_path")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .ok_or_else(|| MonarrError::Parse("missing 'video_path'".into()))?;
    let sidecar_path = req
        .get("sidecar_path")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .ok_or_else(|| MonarrError::Parse("missing 'sidecar_path'".into()))?;

    Ok(SubtitlesSyncTarget::Paths {
        video_path,
        sidecar_path,
        audio_stream_index,
    })
}

fn ensure_canonical_input_path(path: &Path, label: &str) -> Result<()> {
    if path.as_os_str().is_empty() || !path.is_absolute() {
        return Err(MonarrError::Policy(format!(
            "{label} must be a non-empty absolute path"
        )));
    }
    let raw = path
        .to_str()
        .ok_or_else(|| MonarrError::Policy(format!("{label} must be valid UTF-8")))?;
    if raw
        .split(std::path::is_separator)
        .any(|seg| seg == "." || seg == "..")
    {
        return Err(MonarrError::Policy(format!(
            "{label} must not contain '.' or '..' traversal components"
        )));
    }
    if path
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::CurDir))
    {
        return Err(MonarrError::Policy(format!(
            "{label} must not contain '.' or '..' traversal components"
        )));
    }
    Ok(())
}

fn ensure_non_symlink_dir(path: &Path, label: &str) -> Result<()> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|_| MonarrError::Policy(format!("{label} is missing or inaccessible")))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(MonarrError::Policy(format!(
            "{label} must be an existing non-symlink directory"
        )));
    }
    Ok(())
}

fn ensure_no_symlink_components_under_root(root: &Path, target: &Path, label: &str) -> Result<()> {
    let rel = target
        .strip_prefix(root)
        .map_err(|_| MonarrError::Policy(format!("{label} is outside catalog item root")))?;
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        match comp {
            Component::Normal(seg) => {
                cur.push(seg);
                let meta = std::fs::symlink_metadata(&cur).map_err(|_| {
                    MonarrError::Policy(format!("{label} path component is not accessible"))
                })?;
                if meta.file_type().is_symlink() {
                    return Err(MonarrError::Policy(format!(
                        "{label} refuses symlink path component"
                    )));
                }
            }
            Component::CurDir
            | Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => {
                return Err(MonarrError::Policy(format!(
                    "{label} refuses noncanonical path component"
                )));
            }
        }
    }
    Ok(())
}

fn ensure_regular_non_symlink_file(path: &Path, label: &str) -> Result<()> {
    let meta = std::fs::symlink_metadata(path)
        .map_err(|_| MonarrError::NotFound(format!("{label} is missing or inaccessible")))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(MonarrError::Policy(format!(
            "{label} must be an existing regular non-symlink file"
        )));
    }
    Ok(())
}

pub(super) fn validate_track_sync_binding(
    track: &monarr_postprocess::SubtitleTrackRow,
    item: &CatalogItem,
    media_file: &MediaFileEntry,
) -> Result<(PathBuf, PathBuf)> {
    if item.kind.is_restricted() {
        return Err(MonarrError::Policy(
            "subtitle sync is not permitted for restricted catalog items".into(),
        ));
    }
    if media_file.catalog_item_id != item.id || track.catalog_item_id != item.id {
        return Err(MonarrError::Policy(
            "subtitle track ownership does not match catalog item or verified media file".into(),
        ));
    }
    if track.media_file_id != media_file.id {
        return Err(MonarrError::Policy(
            "subtitle track media_file_id does not match verified media file".into(),
        ));
    }
    if track.path.is_empty() || track.path.trim() != track.path {
        return Err(MonarrError::Policy(
            "subtitle sidecar path must be canonical without leading/trailing whitespace".into(),
        ));
    }

    let sidecar_path = PathBuf::from(&track.path);
    ensure_canonical_input_path(&item.root_path, "catalog item root_path")?;
    ensure_canonical_input_path(&media_file.path, "verified media file path")?;
    ensure_canonical_input_path(&sidecar_path, "subtitle sidecar path")?;

    ensure_non_symlink_dir(&item.root_path, "catalog item root_path")?;
    ensure_regular_non_symlink_file(&media_file.path, "verified media file")?;
    ensure_regular_non_symlink_file(&sidecar_path, "subtitle sidecar")?;

    ensure_no_symlink_components_under_root(
        &item.root_path,
        &media_file.path,
        "verified media file",
    )?;
    ensure_no_symlink_components_under_root(&item.root_path, &sidecar_path, "subtitle sidecar")?;

    let canon_root = std::fs::canonicalize(&item.root_path)
        .map_err(|_| MonarrError::Policy("catalog item root_path could not be resolved".into()))?;
    let canon_video = std::fs::canonicalize(&media_file.path)
        .map_err(|_| MonarrError::Policy("verified media file could not be resolved".into()))?;
    let canon_sidecar = std::fs::canonicalize(&sidecar_path)
        .map_err(|_| MonarrError::Policy("subtitle sidecar could not be resolved".into()))?;

    if !canon_video.starts_with(&canon_root) {
        return Err(MonarrError::Policy(
            "verified media file is outside catalog item root".into(),
        ));
    }
    if !canon_sidecar.starts_with(&canon_root) {
        return Err(MonarrError::Policy(
            "subtitle sidecar is outside catalog item root".into(),
        ));
    }

    let _ = monarr_postprocess::validate_sidecar_target_path(&media_file.path, &sidecar_path)?;

    Ok((media_file.path.clone(), sidecar_path))
}

#[cfg(unix)]
fn open_regular_non_symlink_under_root(root: &Path, rel: &Path) -> Result<std::fs::File> {
    use rustix::fs::{open, openat, Mode, OFlags};
    use rustix::io::Errno;

    let mut dir_fd = open(
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .map_err(|err| match err {
        Errno::LOOP | Errno::NOTDIR => MonarrError::Policy(
            "catalog item root_path must be an existing non-symlink directory".into(),
        ),
        _ => MonarrError::Policy("catalog item root_path is missing or inaccessible".into()),
    })?;

    let mut comps = rel.components().peekable();
    while let Some(comp) = comps.next() {
        let Component::Normal(seg) = comp else {
            return Err(MonarrError::Policy(
                "subtitle sidecar refuses noncanonical path component".into(),
            ));
        };
        if comps.peek().is_none() {
            let file_fd = openat(
                &dir_fd,
                seg,
                OFlags::RDONLY | OFlags::NOFOLLOW,
                Mode::empty(),
            )
            .map_err(|err| match err {
                Errno::LOOP => MonarrError::Policy(
                    "subtitle sidecar must be an existing regular non-symlink file".into(),
                ),
                Errno::NOENT => {
                    MonarrError::NotFound("subtitle sidecar is missing or inaccessible".into())
                }
                _ => MonarrError::Policy("subtitle sidecar is missing or inaccessible".into()),
            })?;
            return Ok(std::fs::File::from(file_fd));
        }
        dir_fd = openat(
            &dir_fd,
            seg,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW,
            Mode::empty(),
        )
        .map_err(|err| match err {
            Errno::LOOP => {
                MonarrError::Policy("subtitle sidecar refuses symlink path component".into())
            }
            Errno::NOTDIR => {
                MonarrError::Policy("subtitle sidecar path component is not a directory".into())
            }
            _ => MonarrError::Policy("subtitle sidecar path component is not accessible".into()),
        })?;
    }

    Err(MonarrError::Policy(
        "subtitle sidecar must be an existing regular non-symlink file".into(),
    ))
}

#[cfg(not(unix))]
fn open_regular_non_symlink_under_root(root: &Path, rel: &Path) -> Result<std::fs::File> {
    let full = root.join(rel);
    ensure_no_symlink_components_under_root(root, &full, "subtitle sidecar")?;
    ensure_regular_non_symlink_file(&full, "subtitle sidecar")?;
    std::fs::File::open(&full)
        .map_err(|_| MonarrError::NotFound("subtitle sidecar is missing or inaccessible".into()))
}

fn capture_sidecar_sha256(root: &Path, sidecar_path: &Path) -> Result<String> {
    use std::io::Read;

    let rel = sidecar_path
        .strip_prefix(root)
        .map_err(|_| MonarrError::Policy("subtitle sidecar is outside catalog item root".into()))?;
    let mut file = open_regular_non_symlink_under_root(root, rel)?;
    let meta = file
        .metadata()
        .map_err(|_| MonarrError::Policy("subtitle sidecar is missing or inaccessible".into()))?;
    if !meta.file_type().is_file() {
        return Err(MonarrError::Policy(
            "subtitle sidecar must be an existing regular non-symlink file".into(),
        ));
    }
    let max_bytes = monarr_postprocess::subtitles::MAX_SUBTITLE_BYTES;
    if meta.len() > max_bytes as u64 {
        return Err(MonarrError::Policy(
            "subtitle sidecar exceeds maximum permitted size".into(),
        ));
    }

    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut limited = (&mut file).take((max_bytes + 1) as u64);
    let mut buf = [0u8; 8192];
    let mut total = 0usize;
    loop {
        let n = limited
            .read(&mut buf)
            .map_err(|_| MonarrError::Internal("failed to read subtitle sidecar".into()))?;
        if n == 0 {
            break;
        }
        total += n;
        if total > max_bytes {
            return Err(MonarrError::Policy(
                "subtitle sidecar exceeds maximum permitted size".into(),
            ));
        }
        ctx.update(&buf[..n]);
    }

    Ok(hex::encode(ctx.finish().as_ref()))
}

// Check the contents Monarr last wrote before capturing the revision for the worker.
// Older tracks lack a stored digest and still receive the worker's revision checks.
fn reviewed_sidecar_sha256(
    root: &Path,
    path: &Path,
    track: &monarr_postprocess::SubtitleTrackRow,
) -> Result<String> {
    let current = capture_sidecar_sha256(root, path)?;
    if track
        .sha256
        .as_deref()
        .is_some_and(|stored| stored != current)
    {
        return Err(MonarrError::Policy(
            "conflict: This subtitle differs from the version Monarr saved. The file was kept. Manage the edited file on disk or restore the original to use these controls.".into(),
        ));
    }
    Ok(current)
}

fn deterministic_track_sync_job_id(
    track_id: &str,
    track_updated_at: &str,
    audio_stream_index: Option<u32>,
    media_sha256: &str,
    track_sha256: &str,
) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(b"monarr.subtitle_sync.v1");
    let stream_str = audio_stream_index.map(|i| i.to_string());
    for part in [
        track_id.as_bytes(),
        track_updated_at.as_bytes(),
        stream_str.as_deref().unwrap_or("").as_bytes(),
        media_sha256.as_bytes(),
        track_sha256.as_bytes(),
    ] {
        ctx.update(&(part.len() as u64).to_be_bytes());
        ctx.update(part);
    }
    let digest = ctx.finish();
    format!("sub-sync-{}", hex::encode(&digest.as_ref()[..16]))
}

#[allow(dead_code)]
fn local_file_revision(path: &Path) -> Option<String> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let modified = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    #[cfg(unix)]
    let identity = {
        use std::os::unix::fs::MetadataExt;
        format!(
            "{}:{}:{}:{}",
            metadata.dev(),
            metadata.ino(),
            metadata.ctime(),
            metadata.ctime_nsec()
        )
    };
    #[cfg(not(unix))]
    let identity = "0:0";
    Some(format!("{identity}:{}:{modified}", metadata.len()))
}

#[allow(dead_code)]
fn deterministic_paths_sync_job_id(
    media_file_id: &str,
    sidecar_path: &Path,
    audio_stream_index: Option<u32>,
    media_sha256: &str,
    sidecar_sha256: &str,
) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(b"monarr.subtitle_paths_sync.v1");
    let stream_str = audio_stream_index.map(|i| i.to_string());
    let sidecar_s = sidecar_path.to_string_lossy();
    for part in [
        media_file_id.as_bytes(),
        sidecar_s.as_bytes(),
        stream_str.as_deref().unwrap_or("").as_bytes(),
        media_sha256.as_bytes(),
        sidecar_sha256.as_bytes(),
    ] {
        ctx.update(&(part.len() as u64).to_be_bytes());
        ctx.update(part);
    }
    let digest = ctx.finish();
    format!("sub-psync-{}", hex::encode(&digest.as_ref()[..16]))
}

#[allow(dead_code)]
fn deterministic_delete_track_job_id(
    track_id: &str,
    track_updated_at: &str,
    media_sha256: &str,
    track_sha256: Option<&str>,
    allow_manual: Option<bool>,
    respect_manual_lock: Option<bool>,
) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(b"monarr.subtitle_delete_track.v1");
    let allow_s = match allow_manual {
        Some(true) => "allow:true",
        Some(false) => "allow:false",
        None => "allow:none",
    };
    let respect_s = match respect_manual_lock {
        Some(true) => "respect:true",
        Some(false) => "respect:false",
        None => "respect:none",
    };
    for part in [
        track_id.as_bytes(),
        track_updated_at.as_bytes(),
        media_sha256.as_bytes(),
        track_sha256.unwrap_or("").as_bytes(),
        allow_s.as_bytes(),
        respect_s.as_bytes(),
    ] {
        ctx.update(&(part.len() as u64).to_be_bytes());
        ctx.update(part);
    }
    let digest = ctx.finish();
    format!("sub-del-{}", hex::encode(&digest.as_ref()[..16]))
}

impl MonarrRuntime {
    pub(super) async fn build_subtitle_sync_engine(
        &self,
        audio_stream_index: Option<u32>,
    ) -> monarr_postprocess::SubtitleSyncEngine {
        let (sub_cfg, ffmpeg_bin, ffprobe_bin) = {
            let cfg = self.config.read().await;
            (
                cfg.arr.subtitles.clone(),
                cfg.arr.feeds.ffmpeg_bin.clone(),
                cfg.media.ffprobe_bin.clone(),
            )
        };
        let mut eng = monarr_postprocess::SubtitleSyncEngine::new(
            self.admission.clone(),
            self.memory_budget.clone(),
            &sub_cfg,
            &ffmpeg_bin,
        )
        .with_ffprobe_bin(ffprobe_bin)
        .with_embedded_extractor(monarr_postprocess::EmbeddedTrackExtractor::new(
            self.db.clone(),
            self.admission.clone(),
            ffmpeg_bin,
        ));
        if let Some(index) = audio_stream_index {
            eng = eng.with_audio_stream_index(index);
        }
        eng
    }

    // A replacement can reuse the same filename and track ID. Check the
    // displayed row before deriving the worker's revision and file guards.
    async fn reviewed_subtitle_track(
        &self,
        track_id: &str,
        expected: Option<&Value>,
    ) -> Result<monarr_postprocess::SubtitleTrackRow> {
        let track = monarr_postprocess::providers::get_subtitle_track(&self.db, track_id)
            .await?
            .ok_or_else(|| {
                MonarrError::NotFound(format!("subtitle track '{track_id}' not found"))
            })?;
        if let Some(expected) = expected {
            let current = json!({
                "media_file_id": track.media_file_id,
                "provider": track.provider,
                "provider_sub_id": track.provider_sub_id,
                "updated_at": track.updated_at,
            });
            if expected != &current {
                return Err(MonarrError::Policy(
                    "conflict: This subtitle changed. Refresh the list and review it again.".into(),
                ));
            }
        }
        Ok(track)
    }

    pub(super) async fn cp_subtitles_sync_by_track_id(
        &self,
        track_id: &str,
        audio_stream_index: Option<u32>,
        expected: Option<&Value>,
    ) -> Result<Value> {
        let track = self.reviewed_subtitle_track(track_id, expected).await?;
        self.ensure_item_mutations_allowed(&track.catalog_item_id, "subtitles_sync")
            .await?;

        let item = self
            .db
            .get_catalog_item(&track.catalog_item_id)
            .await?
            .ok_or_else(|| {
                MonarrError::NotFound(format!(
                    "catalog item '{}' for subtitle track '{}' not found",
                    track.catalog_item_id, track.id
                ))
            })?;
        let media_file = self
            .db
            .verified_media_file(&track.media_file_id)
            .await?
            .ok_or_else(|| {
                MonarrError::NotFound(format!(
                    "verified media file '{}' for subtitle track '{}' not found",
                    track.media_file_id, track.id
                ))
            })?;

        let (_video_path, sidecar_path) = validate_track_sync_binding(&track, &item, &media_file)?;
        let media_sha256 = Database::capture_media_revision(&media_file)
            .await?
            .sha256();
        let expected_track_sha256 =
            reviewed_sidecar_sha256(&item.root_path, &sidecar_path, &track)?;
        let expected_track_updated_at = track.updated_at.to_rfc3339();
        let job_id = deterministic_track_sync_job_id(
            &track.id,
            &expected_track_updated_at,
            audio_stream_index,
            &media_sha256,
            &expected_track_sha256,
        );

        let mut detail = serde_json::Map::new();
        detail.insert("track_id".to_string(), Value::String(track.id.clone()));
        if let Some(index) = audio_stream_index {
            detail.insert("audio_stream_index".to_string(), json!(index));
        }
        detail.insert(
            "expected_track_path".to_string(),
            Value::String(track.path.clone()),
        );
        detail.insert(
            "expected_track_updated_at".to_string(),
            Value::String(expected_track_updated_at),
        );
        detail.insert(
            "expected_media_sha256".to_string(),
            Value::String(media_sha256),
        );
        detail.insert(
            "expected_track_sha256".to_string(),
            Value::String(expected_track_sha256),
        );

        let mut spec = monarr_postprocess::EnqueuePostprocessJob::new(
            job_id,
            "subtitles",
            monarr_core::PostProcessJobKind::SubtitleSync,
            false,
        );
        spec.catalog_item_id = Some(item.id);
        spec.media_file_id = Some(media_file.id);
        spec.detail_json = Value::Object(detail);

        let job = self.postprocess_worker.enqueue(&spec).await?;
        self.postprocess_worker.notify_wakeup();
        self.wanted_subtitles_cache.invalidate();
        serde_json::to_value(job).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    #[allow(dead_code)]
    async fn wait_for_subtitle_postprocess_job(
        &self,
        job_id: &str,
        timeout: std::time::Duration,
    ) -> Result<monarr_postprocess::PostProcessJobRecord> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let job = monarr_postprocess::get_postprocess_job(&self.db, job_id)
                .await?
                .ok_or_else(|| {
                    MonarrError::NotFound(format!("postprocess job '{job_id}' not found"))
                })?;
            match job.status {
                monarr_postprocess::PostProcessJobStatus::Succeeded
                | monarr_postprocess::PostProcessJobStatus::Blocked
                | monarr_postprocess::PostProcessJobStatus::DeadLetter
                | monarr_postprocess::PostProcessJobStatus::Cancelled => return Ok(job),
                monarr_postprocess::PostProcessJobStatus::Planned
                | monarr_postprocess::PostProcessJobStatus::Queued
                | monarr_postprocess::PostProcessJobStatus::Running
                | monarr_postprocess::PostProcessJobStatus::RetryWait => {}
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(MonarrError::Internal(format!(
                    "timed out waiting for subtitle postprocess job '{job_id}'"
                )));
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
    }

    #[allow(dead_code)]
    pub(super) async fn cp_subtitles_sync_by_paths(
        &self,
        video_path: PathBuf,
        sidecar_path: PathBuf,
        audio_stream_index: Option<u32>,
    ) -> Result<Value> {
        ensure_canonical_input_path(&video_path, "video_path")?;
        ensure_canonical_input_path(&sidecar_path, "sidecar_path")?;
        ensure_regular_non_symlink_file(&video_path, "video_path")?;
        ensure_regular_non_symlink_file(&sidecar_path, "subtitle sidecar")?;
        let _ = monarr_postprocess::validate_sidecar_target_path(&video_path, &sidecar_path)?;

        let vp_str = video_path.to_string_lossy().to_string();
        let mf_id: String = self
            .db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT id FROM media_files WHERE path = ?1 AND superseded = 0 LIMIT 1",
                    monarr_db::rusqlite::params![vp_str],
                    |r| r.get(0),
                )
                .map_err(|_| {
                    MonarrError::NotFound("verified media file for video_path not found".into())
                })
            })
            .await?;
        let media_file = self.db.verified_media_file(&mf_id).await?.ok_or_else(|| {
            MonarrError::NotFound("verified media file for video_path not found".into())
        })?;
        self.ensure_item_mutations_allowed(&media_file.catalog_item_id, "subtitles_sync")
            .await?;
        let item = self
            .db
            .get_catalog_item(&media_file.catalog_item_id)
            .await?
            .ok_or_else(|| {
                MonarrError::NotFound(format!(
                    "catalog item '{}' for media file '{}' not found",
                    media_file.catalog_item_id, media_file.id
                ))
            })?;
        if item.kind.is_restricted() {
            return Err(MonarrError::Policy(
                "subtitle sync is not permitted for restricted catalog items".into(),
            ));
        }
        ensure_canonical_input_path(&item.root_path, "catalog item root_path")?;
        ensure_non_symlink_dir(&item.root_path, "catalog item root_path")?;
        ensure_no_symlink_components_under_root(
            &item.root_path,
            &video_path,
            "verified media file",
        )?;
        ensure_no_symlink_components_under_root(
            &item.root_path,
            &sidecar_path,
            "subtitle sidecar",
        )?;
        let canon_root = std::fs::canonicalize(&item.root_path).map_err(|_| {
            MonarrError::Policy("catalog item root_path could not be resolved".into())
        })?;
        let canon_video = std::fs::canonicalize(&video_path)
            .map_err(|_| MonarrError::Policy("verified media file could not be resolved".into()))?;
        let canon_sidecar = std::fs::canonicalize(&sidecar_path)
            .map_err(|_| MonarrError::Policy("subtitle sidecar could not be resolved".into()))?;
        if !canon_video.starts_with(&canon_root) || !canon_sidecar.starts_with(&canon_root) {
            return Err(MonarrError::Policy(
                "media or sidecar path is outside catalog item root".into(),
            ));
        }

        let media_sha256 = Database::capture_media_revision(&media_file)
            .await?
            .sha256();
        let expected_sidecar_sha256 = capture_sidecar_sha256(&item.root_path, &sidecar_path)?;
        let expected_sidecar_revision = local_file_revision(&sidecar_path).ok_or_else(|| {
            MonarrError::Policy("subtitle sidecar revision unavailable before sync".into())
        })?;

        let job_id = deterministic_paths_sync_job_id(
            &media_file.id,
            &sidecar_path,
            audio_stream_index,
            &media_sha256,
            &expected_sidecar_sha256,
        );
        let mut detail = serde_json::Map::new();
        detail.insert(
            "video_path".to_string(),
            Value::String(video_path.to_string_lossy().into_owned()),
        );
        detail.insert(
            "sidecar_path".to_string(),
            Value::String(sidecar_path.to_string_lossy().into_owned()),
        );
        if let Some(index) = audio_stream_index {
            detail.insert("audio_stream_index".to_string(), json!(index));
        }
        detail.insert(
            "expected_media_sha256".to_string(),
            Value::String(media_sha256),
        );
        detail.insert(
            "expected_sidecar_sha256".to_string(),
            Value::String(expected_sidecar_sha256),
        );
        detail.insert(
            "expected_sidecar_revision".to_string(),
            Value::String(expected_sidecar_revision),
        );

        let mut spec = monarr_postprocess::EnqueuePostprocessJob::new(
            job_id,
            "subtitles",
            monarr_core::PostProcessJobKind::SubtitleSync,
            false,
        );
        spec.catalog_item_id = Some(item.id);
        spec.media_file_id = Some(media_file.id);
        spec.detail_json = Value::Object(detail);

        let enqueued = self.postprocess_worker.enqueue(&spec).await?;
        self.postprocess_worker.notify_wakeup();
        let done = self
            .wait_for_subtitle_postprocess_job(&enqueued.id, std::time::Duration::from_secs(90))
            .await?;
        self.wanted_subtitles_cache.invalidate();
        match done.status {
            monarr_postprocess::PostProcessJobStatus::Succeeded => Ok(done.result_json),
            monarr_postprocess::PostProcessJobStatus::Blocked => Err(MonarrError::Policy(
                done.last_error
                    .unwrap_or_else(|| "subtitle sync blocked".into()),
            )),
            _ => Err(MonarrError::Internal(
                done.last_error
                    .unwrap_or_else(|| "subtitle sync failed".into()),
            )),
        }
    }

    #[allow(dead_code)]
    pub(super) async fn cp_subtitles_delete_track(&self, req: &Value) -> Result<Value> {
        let track_id = req
            .get("track_id")
            .or_else(|| req.get("id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing 'track_id'".into()))?;
        let track = self
            .reviewed_subtitle_track(track_id, req.get("expected"))
            .await?;
        self.ensure_item_mutations_allowed(&track.catalog_item_id, "subtitles_delete_track")
            .await?;

        let item = self
            .db
            .get_catalog_item(&track.catalog_item_id)
            .await?
            .ok_or_else(|| {
                MonarrError::NotFound(format!(
                    "catalog item '{}' for subtitle track '{}' not found",
                    track.catalog_item_id, track.id
                ))
            })?;
        let media_file = self
            .db
            .verified_media_file(&track.media_file_id)
            .await?
            .ok_or_else(|| {
                MonarrError::NotFound(format!(
                    "verified media file '{}' for subtitle track '{}' not found",
                    track.media_file_id, track.id
                ))
            })?;
        if item.kind.is_restricted() {
            return Err(MonarrError::Policy(
                "subtitle delete is not permitted for restricted catalog items".into(),
            ));
        }
        if media_file.catalog_item_id != item.id || track.catalog_item_id != item.id {
            return Err(MonarrError::Policy(
                "subtitle track ownership does not match catalog item or verified media file"
                    .into(),
            ));
        }

        let sidecar_path = PathBuf::from(&track.path);
        ensure_canonical_input_path(&item.root_path, "catalog item root_path")?;
        ensure_canonical_input_path(&media_file.path, "verified media file path")?;
        ensure_canonical_input_path(&sidecar_path, "subtitle sidecar path")?;
        ensure_non_symlink_dir(&item.root_path, "catalog item root_path")?;
        ensure_regular_non_symlink_file(&media_file.path, "verified media file")?;
        ensure_no_symlink_components_under_root(
            &item.root_path,
            &media_file.path,
            "verified media file",
        )?;
        let _ = monarr_postprocess::validate_sidecar_target_path(&media_file.path, &sidecar_path)?;

        let (expected_track_sha256, expected_track_revision) =
            match std::fs::symlink_metadata(&sidecar_path) {
                Ok(_) => {
                    ensure_no_symlink_components_under_root(
                        &item.root_path,
                        &sidecar_path,
                        "subtitle sidecar",
                    )?;
                    ensure_regular_non_symlink_file(&sidecar_path, "subtitle sidecar")?;
                    let sha = reviewed_sidecar_sha256(&item.root_path, &sidecar_path, &track)?;
                    let rev = local_file_revision(&sidecar_path);
                    (Some(sha), rev)
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, None),
                Err(e) => return Err(MonarrError::Io(e)),
            };

        let allow_manual = req.get("allow_manual").and_then(Value::as_bool);
        let respect_manual = req.get("respect_manual_lock").and_then(Value::as_bool);
        let media_sha256 = Database::capture_media_revision(&media_file)
            .await?
            .sha256();
        let expected_track_updated_at = track.updated_at.to_rfc3339();
        let job_id = deterministic_delete_track_job_id(
            &track.id,
            &expected_track_updated_at,
            &media_sha256,
            expected_track_sha256.as_deref(),
            allow_manual,
            respect_manual,
        );

        let mut detail = serde_json::Map::new();
        detail.insert("action".to_string(), Value::String("delete_track".into()));
        detail.insert("track_id".to_string(), Value::String(track.id.clone()));
        detail.insert(
            "expected_track_path".to_string(),
            Value::String(track.path.clone()),
        );
        detail.insert(
            "expected_track_updated_at".to_string(),
            Value::String(expected_track_updated_at),
        );
        detail.insert(
            "expected_media_sha256".to_string(),
            Value::String(media_sha256),
        );
        if let Some(ref sha) = expected_track_sha256 {
            detail.insert(
                "expected_track_sha256".to_string(),
                Value::String(sha.clone()),
            );
        }
        if let Some(ref rev) = expected_track_revision {
            detail.insert(
                "expected_track_revision".to_string(),
                Value::String(rev.clone()),
            );
        }
        if let Some(allow_manual) = allow_manual {
            detail.insert("allow_manual".to_string(), json!(allow_manual));
        }
        if let Some(respect_manual) = respect_manual {
            detail.insert("respect_manual_lock".to_string(), json!(respect_manual));
        }

        let dry_run = req.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
        if dry_run {
            return Ok(json!({
                "dry_run": true,
                "deleted": false,
                "track_id": track.id,
                "file_removed": false,
            }));
        }

        let mut spec = monarr_postprocess::EnqueuePostprocessJob::new(
            job_id,
            "subtitles",
            monarr_core::PostProcessJobKind::SubtitleFetch,
            false,
        );
        spec.catalog_item_id = Some(item.id);
        spec.media_file_id = Some(media_file.id);
        spec.detail_json = Value::Object(detail);

        let enqueued = self.postprocess_worker.enqueue(&spec).await?;
        self.postprocess_worker.notify_wakeup();
        let done = self
            .wait_for_subtitle_postprocess_job(&enqueued.id, std::time::Duration::from_secs(30))
            .await?;
        self.wanted_subtitles_cache.invalidate();
        match done.status {
            monarr_postprocess::PostProcessJobStatus::Succeeded => Ok(done.result_json),
            monarr_postprocess::PostProcessJobStatus::Blocked => Err(MonarrError::Policy(
                done.last_error
                    .unwrap_or_else(|| "subtitle track delete blocked".into()),
            )),
            _ => Err(MonarrError::Internal(
                done.last_error
                    .unwrap_or_else(|| "subtitle track delete failed".into()),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use monarr_core::{CatalogItem, MediaKind};
    use tempfile::tempdir;

    fn sample_item(root: PathBuf, kind: MediaKind) -> CatalogItem {
        let now = Utc::now();
        CatalogItem {
            id: "item-1".into(),
            kind,
            title: "Sample".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: root,
            status: "active".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        }
    }

    fn sample_media_file(item_id: &str, path: PathBuf) -> MediaFileEntry {
        MediaFileEntry {
            id: "mf-1".into(),
            catalog_item_id: item_id.into(),
            path,
            size_bytes: 128,
            dev: 1,
            ino: 1,
            quality_label: "1080p".into(),
            score: 100,
            source_info_hash: None,
            imported_at: Utc::now(),
        }
    }

    fn sample_track(
        item_id: &str,
        media_file_id: &str,
        path: &Path,
    ) -> monarr_postprocess::SubtitleTrackRow {
        monarr_postprocess::SubtitleTrackRow {
            id: "track-1".into(),
            media_file_id: media_file_id.into(),
            catalog_item_id: item_id.into(),
            path: path.to_string_lossy().into_owned(),
            language: "en".into(),
            format: "srt".into(),
            forced: false,
            hearing_impaired: false,
            provider: None,
            provider_sub_id: None,
            release_name: None,
            score: None,
            hash_matched: false,
            synced: false,
            sync_engine: String::new(),
            sync_offset_ms: None,
            sync_error: None,
            size_bytes: 64,
            sha256: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn subtitles_track_sync_rejects_empty_and_mixed_requests() {
        assert!(parse_subtitles_sync_request(&json!({ "track_id": "" })).is_err());
        assert!(parse_subtitles_sync_request(&json!({ "track_id": "   " })).is_err());
        assert!(parse_subtitles_sync_request(&json!({ "track_id": " track-1 " })).is_err());
        assert!(parse_subtitles_sync_request(&json!({ "track_id": 42 })).is_err());
        assert!(parse_subtitles_sync_request(&json!({
            "track_id": "track-1",
            "video_path": "/tmp/movie.mkv",
        }))
        .is_err());
        assert!(parse_subtitles_sync_request(&json!({
            "track_id": "track-1",
            "sidecar_path": "/tmp/movie.en.srt",
        }))
        .is_err());
        assert!(parse_subtitles_sync_request(&json!({
            "track_id": "track-1",
            "dry_run": true,
        }))
        .is_err());
        assert!(parse_subtitles_sync_request(&json!({
            "track_id": "track-1",
            "dry_run": "yes",
        }))
        .is_err());

        let parsed_track = parse_subtitles_sync_request(&json!({
            "track_id": "track-1",
            "audio_stream_index": 2,
        }))
        .expect("valid track_id request");
        assert_eq!(
            parsed_track,
            SubtitlesSyncTarget::TrackId {
                track_id: "track-1".into(),
                audio_stream_index: Some(2),
            }
        );

        let parsed_paths = parse_subtitles_sync_request(&json!({
            "video_path": "/tmp/movie.mkv",
            "sidecar_path": "/tmp/movie.en.srt",
            "audio_stream_index": 1,
        }))
        .expect("valid path mode request");
        assert_eq!(
            parsed_paths,
            SubtitlesSyncTarget::Paths {
                video_path: PathBuf::from("/tmp/movie.mkv"),
                sidecar_path: PathBuf::from("/tmp/movie.en.srt"),
                audio_stream_index: Some(1),
            }
        );
    }

    #[test]
    fn subtitles_track_sync_rejects_mismatched_owner_restricted_and_outside_root() {
        let root_dir = tempdir().expect("root tempdir");
        let outside_dir = tempdir().expect("outside tempdir");
        let video = root_dir.path().join("Movie.mkv");
        let valid_sub = root_dir.path().join("Movie.en.srt");
        let wrong_stem_sub = root_dir.path().join("Other.en.srt");
        let outside_video = outside_dir.path().join("Movie.mkv");
        let outside_sub = outside_dir.path().join("Movie.en.srt");
        std::fs::write(&video, b"video").unwrap();
        std::fs::write(&valid_sub, b"1\n00:00:00,000 --> 00:00:01,000\nhi\n").unwrap();
        std::fs::write(&wrong_stem_sub, b"1\n00:00:00,000 --> 00:00:01,000\nhi\n").unwrap();
        std::fs::write(&outside_video, b"video").unwrap();
        std::fs::write(&outside_sub, b"1\n00:00:00,000 --> 00:00:01,000\nhi\n").unwrap();

        let item = sample_item(root_dir.path().to_path_buf(), MediaKind::Movie);
        let media_file = sample_media_file(&item.id, video.clone());
        let valid_track = sample_track(&item.id, &media_file.id, &valid_sub);
        assert!(validate_track_sync_binding(&valid_track, &item, &media_file).is_ok());

        let restricted_item = sample_item(root_dir.path().to_path_buf(), MediaKind::Adult);
        let mut wrong_owner_file = media_file.clone();
        wrong_owner_file.catalog_item_id = "other-item".into();
        assert!(validate_track_sync_binding(&valid_track, &restricted_item, &media_file).is_err());
        assert!(validate_track_sync_binding(&valid_track, &item, &wrong_owner_file).is_err());

        let wrong_stem_track = sample_track(&item.id, &media_file.id, &wrong_stem_sub);
        assert!(validate_track_sync_binding(&wrong_stem_track, &item, &media_file).is_err());

        let outside_track = sample_track(&item.id, &media_file.id, &outside_sub);
        let outside_file = sample_media_file(&item.id, outside_video);
        assert!(validate_track_sync_binding(&outside_track, &item, &outside_file).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn subtitles_track_sync_rejects_symlink_destination() {
        let root_dir = tempdir().expect("root tempdir");
        let outside_dir = tempdir().expect("outside tempdir");
        let video = root_dir.path().join("Movie.mkv");
        let real_target = outside_dir.path().join("Target.en.srt");
        let symlink_sub = root_dir.path().join("Movie.en.srt");
        std::fs::write(&video, b"video").unwrap();
        std::fs::write(&real_target, b"1\n00:00:00,000 --> 00:00:01,000\nhi\n").unwrap();
        std::os::unix::fs::symlink(&real_target, &symlink_sub).unwrap();

        let item = sample_item(root_dir.path().to_path_buf(), MediaKind::Movie);
        let media_file = sample_media_file(&item.id, video);
        let track = sample_track(&item.id, &media_file.id, &symlink_sub);
        assert!(validate_track_sync_binding(&track, &item, &media_file).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn subtitles_track_sync_rejects_symlink_root_noncanonical_and_hides_raw_paths() {
        let base_dir = tempdir().expect("base tempdir");
        let real_root = base_dir.path().join("real-root");
        let symlink_root = base_dir.path().join("linked-root");
        std::fs::create_dir_all(&real_root).unwrap();
        std::os::unix::fs::symlink(&real_root, &symlink_root).unwrap();

        let video = real_root.join("Movie.mkv");
        let sub = real_root.join("Movie.en.srt");
        std::fs::write(&video, b"video").unwrap();
        std::fs::write(&sub, b"1\n00:00:00,000 --> 00:00:01,000\nhi\n").unwrap();

        // Symlink root_path must be rejected even when video and sidecar are regular files inside it.
        let linked_item = sample_item(symlink_root.clone(), MediaKind::Movie);
        let linked_video = symlink_root.join("Movie.mkv");
        let linked_sub = symlink_root.join("Movie.en.srt");
        let linked_mf = sample_media_file(&linked_item.id, linked_video);
        let linked_track = sample_track(&linked_item.id, &linked_mf.id, &linked_sub);
        let err_root = validate_track_sync_binding(&linked_track, &linked_item, &linked_mf)
            .expect_err("symlink root_path must be rejected");
        assert!(!err_root
            .to_string()
            .contains(&symlink_root.to_string_lossy().to_string()));

        // Relative and noncanonical '.' / '..' paths must be rejected without leaking raw paths.
        let item = sample_item(real_root.clone(), MediaKind::Movie);
        let mf = sample_media_file(&item.id, video);
        for bad_path in [
            PathBuf::from("Movie.en.srt"),
            real_root.join("./Movie.en.srt"),
            real_root.join("../real-root/Movie.en.srt"),
        ] {
            let bad_track = sample_track(&item.id, &mf.id, &bad_path);
            let err = validate_track_sync_binding(&bad_track, &item, &mf)
                .expect_err("noncanonical or relative track path must be rejected");
            assert!(!err
                .to_string()
                .contains(&real_root.to_string_lossy().to_string()));
        }
    }

    #[tokio::test]
    async fn subtitles_track_sync_enqueues_and_replays_deterministic_job() {
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path().join("movies");
        std::fs::create_dir_all(&root).unwrap();
        let video = root.join("Movie.mkv");
        let sub = root.join("Movie.en.srt");
        std::fs::write(&video, b"video-bytes-for-revision").unwrap();
        std::fs::write(&sub, b"1\n00:00:00,000 --> 00:00:01,000\nhi\n").unwrap();

        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.path().to_path_buf();
        cfg.general.db_path = Some(tmp.path().join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.media_subtitles = true;
        cfg.modules.media_movies = true;
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        let item = sample_item(root, MediaKind::Movie);
        rt.db.upsert_catalog_item(&item).await.unwrap();
        let mf = MediaFileEntry {
            id: "mf-sync-1".into(),
            quality_label: "1080p".into(),
            score: 100,
            ..MediaFileEntry::discovered(
                &item.id,
                video.clone(),
                &std::fs::metadata(&video).unwrap(),
            )
        };
        rt.db.insert_media_file(&mf).await.unwrap();
        let track = sample_track(&item.id, &mf.id, &sub);
        monarr_postprocess::providers::upsert_subtitle_track(&rt.db, &track)
            .await
            .unwrap();

        let err_dry = rt
            .cp_subtitles_sync(json!({
                "track_id": track.id,
                "dry_run": true,
            }))
            .await
            .expect_err("dry_run must not be accepted as a real run");
        assert!(matches!(err_dry, MonarrError::Policy(_)));

        let job1 = rt
            .cp_subtitles_sync(json!({
                "track_id": track.id,
                "audio_stream_index": 1,
                "arbitrary_extra": "must-not-appear",
            }))
            .await
            .expect("enqueue subtitle_sync job");
        assert_eq!(job1["module_id"], "subtitles");
        assert_eq!(job1["job_kind"], "subtitle_sync");
        assert_eq!(job1["status"], "queued");
        assert_eq!(job1["dry_run"], false);
        assert_eq!(job1["catalog_item_id"], item.id);
        assert_eq!(job1["media_file_id"], mf.id);
        assert_eq!(job1["detail_json"]["track_id"], track.id);
        assert_eq!(job1["detail_json"]["audio_stream_index"], 1);
        assert_eq!(job1["detail_json"]["expected_track_path"], track.path);
        assert!(job1["detail_json"]["expected_track_updated_at"].is_string());
        assert_eq!(
            job1["detail_json"]["expected_media_sha256"]
                .as_str()
                .map(str::len),
            Some(64)
        );
        let expected_sub_sha = hex::encode(
            ring::digest::digest(
                &ring::digest::SHA256,
                b"1\n00:00:00,000 --> 00:00:01,000\nhi\n",
            )
            .as_ref(),
        );
        assert_eq!(
            job1["detail_json"]["expected_track_sha256"],
            expected_sub_sha
        );
        assert!(job1["detail_json"].get("arbitrary_extra").is_none());

        let job2 = rt
            .cp_subtitles_sync(json!({
                "track_id": track.id,
                "audio_stream_index": 1,
            }))
            .await
            .expect("replay deterministic subtitle_sync job");
        assert_eq!(job2["id"], job1["id"]);

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn subtitles_track_sync_captures_exact_track_digest_and_changes_job_id_on_edit() {
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path().join("movies");
        std::fs::create_dir_all(&root).unwrap();
        let video = root.join("Movie.mkv");
        let sub = root.join("Movie.en.srt");
        let initial_bytes = b"1\n00:00:00,000 --> 00:00:01,000\ninitial\n";
        let edited_bytes = b"1\n00:00:00,000 --> 00:00:01,000\nedited\n";
        std::fs::write(&video, b"video-bytes-for-revision").unwrap();
        std::fs::write(&sub, initial_bytes).unwrap();

        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.path().to_path_buf();
        cfg.general.db_path = Some(tmp.path().join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.media_subtitles = true;
        cfg.modules.media_movies = true;
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        let item = sample_item(root, MediaKind::Movie);
        rt.db.upsert_catalog_item(&item).await.unwrap();
        let mf = MediaFileEntry {
            id: "mf-sync-digest".into(),
            quality_label: "1080p".into(),
            score: 100,
            ..MediaFileEntry::discovered(
                &item.id,
                video.clone(),
                &std::fs::metadata(&video).unwrap(),
            )
        };
        rt.db.insert_media_file(&mf).await.unwrap();
        let mut track = sample_track(&item.id, &mf.id, &sub);
        // A legacy track lacks a stored hash. Bind each queued job to the current bytes.
        assert!(track.sha256.is_none());
        monarr_postprocess::providers::upsert_subtitle_track(&rt.db, &track)
            .await
            .unwrap();

        let job1 = rt
            .cp_subtitles_sync(json!({ "track_id": track.id }))
            .await
            .expect("enqueue initial subtitle_sync job");
        let expected_sha1 =
            hex::encode(ring::digest::digest(&ring::digest::SHA256, initial_bytes).as_ref());
        assert_eq!(job1["detail_json"]["expected_track_sha256"], expected_sha1);

        std::fs::write(&sub, edited_bytes).unwrap();
        let job2 = rt
            .cp_subtitles_sync(json!({ "track_id": track.id }))
            .await
            .expect("enqueue edited subtitle_sync job");
        let expected_sha2 =
            hex::encode(ring::digest::digest(&ring::digest::SHA256, edited_bytes).as_ref());
        assert_eq!(job2["detail_json"]["expected_track_sha256"], expected_sha2);
        assert_ne!(job2["id"], job1["id"]);

        // A known version must never be silently replaced by the file just found on disk.
        track.provider = Some("manual_upload".into());
        track.sha256 = Some(expected_sha1);
        monarr_postprocess::providers::upsert_subtitle_track(&rt.db, &track)
            .await
            .unwrap();
        let request = json!({ "track_id": track.id, "respect_manual_lock": false });
        for result in [
            rt.cp_subtitles_sync(request.clone()).await,
            rt.cp_subtitles_delete_track(&request).await,
        ] {
            assert!(matches!(result, Err(MonarrError::Policy(msg))
                if msg.starts_with("conflict: This subtitle differs") && !msg.contains(&track.path)));
        }
        assert_eq!(std::fs::read(&sub).unwrap(), edited_bytes);

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }

    #[tokio::test]
    async fn subtitles_delete_track_and_paths_sync_helpers_enforce_claims_and_locks() {
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path().join("movies");
        std::fs::create_dir_all(&root).unwrap();
        let video = root.join("Movie.mkv");
        let sub = root.join("Movie.en.srt");
        let sub_bytes = b"1\n00:00:01,000 --> 00:00:03,000\nHello world\n";
        std::fs::write(&video, b"video-bytes-for-helpers").unwrap();
        std::fs::write(&sub, sub_bytes).unwrap();

        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.path().to_path_buf();
        cfg.general.db_path = Some(tmp.path().join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.media_subtitles = true;
        cfg.modules.media_movies = true;
        cfg.modules.web = false;
        cfg.arr.subtitles.sync_mode = "disabled".to_string();
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let rt = MonarrRuntime::build_for_serve(cfg)
            .await
            .expect("build runtime");

        let item = sample_item(root, MediaKind::Movie);
        rt.db.upsert_catalog_item(&item).await.unwrap();
        let mf = MediaFileEntry {
            id: "mf-helper-1".into(),
            quality_label: "1080p".into(),
            score: 100,
            ..MediaFileEntry::discovered(
                &item.id,
                video.clone(),
                &std::fs::metadata(&video).unwrap(),
            )
        };
        rt.db.insert_media_file(&mf).await.unwrap();
        let mut track = sample_track(&item.id, &mf.id, &sub);
        track.provider = Some("manual_upload".into());
        track.sha256 = Some(hex::encode(
            ring::digest::digest(&ring::digest::SHA256, sub_bytes).as_ref(),
        ));
        track.size_bytes = sub_bytes.len() as i64;
        monarr_postprocess::providers::upsert_subtitle_track(&rt.db, &track)
            .await
            .unwrap();

        // 1. Paths sync routes through PostProcessWorker and records SubtitleHistoryRow.
        let sync_res = rt
            .cp_subtitles_sync_by_paths(video.clone(), sub.clone(), None)
            .await
            .expect("cp_subtitles_sync_by_paths");
        assert_eq!(sync_res["synced"], false);
        assert_eq!(sync_res["sync_engine"], "none");
        let hist =
            monarr_postprocess::providers::list_subtitle_history(&rt.db, Some(&item.id), 10, 0)
                .await
                .unwrap();
        assert_eq!(hist.len(), 1);
        assert_eq!(hist[0].action, "sync_failed");

        // 2. delete_track refuses manual-locked track when respect_manual_lock is true.
        let locked_err = rt
            .cp_subtitles_delete_track(&json!({
                "track_id": track.id,
                "respect_manual_lock": true,
            }))
            .await
            .expect_err("manual-locked track must be blocked");
        assert!(matches!(locked_err, MonarrError::Policy(_)));
        assert!(sub.exists());

        // 3. delete_track succeeds when respect_manual_lock is explicitly false and records deleted history.
        let del_res = rt
            .cp_subtitles_delete_track(&json!({
                "track_id": track.id,
                "respect_manual_lock": false,
            }))
            .await
            .expect("cp_subtitles_delete_track");
        assert_eq!(del_res["deleted"], true);
        assert_eq!(del_res["file_removed"], true);
        assert!(!sub.exists());
        rt.shutdown(std::time::Duration::from_secs(2)).await;
        assert!(
            monarr_postprocess::providers::get_subtitle_track(&rt.db, &track.id)
                .await
                .unwrap()
                .is_none()
        );

        rt.shutdown(std::time::Duration::from_secs(2)).await;
    }
}
