//! Native Monarr Live TV DVR scheduler, MPEG-TS capture, packet-copy remux, and crash recovery.

pub mod sports;

use crate::epg::resolve_programmes_for_channels;
use crate::proxy::web_player::resolve_buffered_ts_profile;
use crate::proxy::{ClientConnectMeta, SubscribeOutcome};
use crate::{opt_nonempty_str, LiveTvEngine};
use chrono::{DateTime, Utc};
use monarr_core::{CatalogItem, DeletePolicy, MediaKind, MonarrError, MonarrEvent, Result};
use monarr_db::livetv::{
    LiveTvChannelRow, LiveTvDvrRecordingRow, LiveTvDvrRuleRow, LiveTvEpgProgrammeRow,
    LiveTvSourceRow,
};
use monarr_db::MediaFileEntry;
use monarr_kernel::ffmpeg::{build_dvr_remux_args, redact_ffmpeg_argv};
use regex::RegexBuilder;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

#[derive(Default)]
struct ActiveDvrState {
    jobs: HashMap<String, CancellationToken>,
    capturing_channels: HashMap<String, String>,
    /// Recordings asked to give up their post-padding, and when they were last asked.
    yield_requested: HashMap<String, Instant>,
}

/// Note on a completed recording whose stream stopped before its end time.
const ENDED_EARLY_NOTE: &str = "upstream stream ended before scheduled stop time";
const DVR_RESUBSCRIBE_GRACE_WINDOW: Duration = Duration::from_secs(8);

/// How long a yield request counts. A recording that still waits repeats it on every DVR tick.
const YIELD_REQUEST_TTL: Duration = Duration::from_secs(45);

static ACTIVE_DVR_STATE: LazyLock<Mutex<ActiveDvrState>> =
    LazyLock::new(|| Mutex::new(ActiveDvrState::default()));

struct ActiveDvrGuard(String);

impl Drop for ActiveDvrGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = ACTIVE_DVR_STATE.lock() {
            g.jobs.remove(&self.0);
            g.yield_requested.remove(&self.0);
            g.capturing_channels.retain(|_, rec_id| rec_id != &self.0);
        }
    }
}

struct ActiveChannelCaptureGuard {
    channel_id: String,
    rec_id: String,
}

impl Drop for ActiveChannelCaptureGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = ACTIVE_DVR_STATE.lock() {
            if g.capturing_channels.get(&self.channel_id) == Some(&self.rec_id) {
                g.capturing_channels.remove(&self.channel_id);
            }
        }
    }
}

fn is_dvr_job_active(id: &str) -> bool {
    ACTIVE_DVR_STATE
        .lock()
        .is_ok_and(|g| g.jobs.contains_key(id))
}

fn is_yield_requested(id: &str) -> bool {
    ACTIVE_DVR_STATE.lock().is_ok_and(|g| {
        g.yield_requested
            .get(id)
            .is_some_and(|at| at.elapsed() < YIELD_REQUEST_TTL)
    })
}

#[derive(Clone)]
struct DvrCancelTokens {
    app: CancellationToken,
    lifecycle: CancellationToken,
}

impl DvrCancelTokens {
    async fn cancelled(&self) {
        tokio::select! {
            _ = self.app.cancelled() => {}
            _ = self.lifecycle.cancelled() => {}
        }
    }
}

struct DvrTaskLifecycleInner {
    cancel: CancellationToken,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    /// Cached compiled title regexes keyed by `(rule_id, title_regex)` so the 15s
    /// scheduler tick avoids recompiling unchanged rules.
    regex_cache: HashMap<(String, String), regex::Regex>,
}

/// Owned lifecycle registry for spawned DVR recording tasks.
///
/// Tracks spawned `JoinHandle`s and coordinates cancellation and graceful drain
/// on module shutdown without holding locks across `.await`.
pub(crate) struct DvrTaskLifecycle {
    inner: Mutex<DvrTaskLifecycleInner>,
    capture_ended: Notify,
}

impl DvrTaskLifecycle {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(DvrTaskLifecycleInner {
                cancel: CancellationToken::new(),
                tasks: Vec::new(),
                regex_cache: HashMap::new(),
            }),
            capture_ended: Notify::new(),
        }
    }

    pub(crate) fn get_or_compile_rule_regex(
        &self,
        rule_id: &str,
        title_regex: &str,
    ) -> Option<regex::Regex> {
        if let Ok(g) = self.inner.lock() {
            if let Some(re) = g
                .regex_cache
                .get(&(rule_id.to_string(), title_regex.to_string()))
            {
                return Some(re.clone());
            }
        }
        let re = RegexBuilder::new(title_regex)
            .case_insensitive(true)
            .size_limit(256 * 1024)
            .build()
            .ok()?;
        if let Ok(mut g) = self.inner.lock() {
            const MAX_CACHED_DVR_REGEXES: usize = 512;
            if g.regex_cache.len() >= MAX_CACHED_DVR_REGEXES {
                g.regex_cache.clear();
            }
            g.regex_cache
                .insert((rule_id.to_string(), title_regex.to_string()), re.clone());
        }
        Some(re)
    }

    pub(crate) fn prune_rule_regex_cache(&self, active_rules: &[LiveTvDvrRuleRow]) {
        if let Ok(mut g) = self.inner.lock() {
            if g.regex_cache.is_empty() {
                return;
            }
            let keep: HashSet<(&str, &str)> = active_rules
                .iter()
                .map(|r| (r.id.as_str(), r.title_regex.as_str()))
                .collect();
            g.regex_cache
                .retain(|(id, pat), _| keep.contains(&(id.as_str(), pat.as_str())));
        }
    }

    /// Resolves once a capture has released its channel and upstream slot.
    pub(crate) async fn capture_ended(&self) {
        self.capture_ended.notified().await;
    }

    pub(crate) fn reset_for_run(&self) {
        if let Ok(mut g) = self.inner.lock() {
            g.tasks.retain(|h| !h.is_finished());
            if g.cancel.is_cancelled() && g.tasks.is_empty() {
                g.cancel = CancellationToken::new();
            }
        }
    }

    pub(crate) fn child_token(&self) -> CancellationToken {
        self.inner
            .lock()
            .map(|g| g.cancel.child_token())
            .unwrap_or_else(|_| {
                let tok = CancellationToken::new();
                tok.cancel();
                tok
            })
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.inner
            .lock()
            .map(|g| g.cancel.is_cancelled())
            .unwrap_or(true)
    }

    pub(crate) fn try_spawn<F, Fut>(&self, app_cancel: &CancellationToken, make_fut: F) -> bool
    where
        F: FnOnce(CancellationToken) -> Fut,
        Fut: std::future::Future<Output = ()> + Send + 'static,
    {
        let Ok(mut g) = self.inner.lock() else {
            return false;
        };
        g.tasks.retain(|h| !h.is_finished());
        if g.cancel.is_cancelled() || app_cancel.is_cancelled() {
            return false;
        }
        let lifecycle_tok = g.cancel.child_token();
        let handle = tokio::spawn(make_fut(lifecycle_tok));
        g.tasks.push(handle);
        true
    }

    pub(crate) async fn shutdown_and_drain(&self) {
        let handles = {
            let Ok(mut g) = self.inner.lock() else {
                return;
            };
            g.cancel.cancel();
            std::mem::take(&mut g.tasks)
        };
        for handle in handles {
            let _ = handle.await;
        }
    }
}

fn recording_window(
    start_utc: i64,
    stop_utc: i64,
    pre_pad_mins: i64,
    post_pad_mins: i64,
) -> (i64, i64) {
    (
        start_utc.saturating_sub(pre_pad_mins.saturating_mul(60)),
        stop_utc.saturating_add(post_pad_mins.saturating_mul(60)),
    )
}

fn windows_overlap(a_start: i64, a_stop: i64, b_start: i64, b_stop: i64) -> bool {
    a_start < b_stop && b_start < a_stop
}

/// Library target of a recording or rule. "Other" in the UI is stored as "dvr".
fn parse_target_kind(raw: Option<&Value>) -> String {
    match opt_nonempty_str(raw)
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("movie") => "movie",
        Some("dvr" | "other") => "dvr",
        _ => "tv",
    }
    .into()
}

fn is_active_or_scheduled_status(status: &str) -> bool {
    matches!(status, "scheduled" | "recording" | "remuxing")
}

fn is_tuner_or_remux_active_status(status: &str) -> bool {
    matches!(status, "recording" | "remuxing")
}

/// Guide rows that a newer row for the same show overlaps. The guide moved the show, and the old
/// row is only still there because no complete ingest has removed it yet.
fn superseded_programmes(guide: &HashMap<String, Vec<LiveTvEpgProgrammeRow>>) -> HashSet<i64> {
    let mut out = HashSet::new();
    for list in guide.values() {
        // Rows are sorted by start time.
        for (i, a) in list.iter().enumerate() {
            for b in list[i + 1..]
                .iter()
                .take_while(|b| b.start_utc < a.stop_utc)
                .filter(|b| b.title == a.title && a.id > 0 && b.id > 0)
            {
                out.insert(a.id.min(b.id));
            }
        }
    }
    out
}

/// Whether guide changes may move this recording: it has not started, and the user did not set its
/// times by hand.
fn follows_guide(r: &LiveTvDvrRecordingRow) -> bool {
    r.status == "scheduled"
        && r.kind != "manual"
        && !is_dvr_job_active(&r.id)
        && !sports::is_sports_marker_recording(r)
}

/// Whether the programme this recording was scheduled for was deleted from the guide or replaced by
/// a newer row.
fn lost_its_programme(r: &LiveTvDvrRecordingRow, superseded: &HashSet<i64>) -> bool {
    follows_guide(r) && r.epg_programme_id.is_none_or(|id| superseded.contains(&id))
}

/// Whether `p` can be the show of `r` at a new time that no longer overlaps the old one. Without
/// matching episode names only a move within half a day counts, so that the next day's episode of a
/// daily show is not mistaken for this one.
fn is_same_show_moved(r: &LiveTvDvrRecordingRow, p: &LiveTvEpgProgrammeRow) -> bool {
    r.title == p.title
        && match (&r.subtitle, &p.subtitle) {
            (Some(a), Some(b)) => a == b,
            _ => (r.start_utc - p.start_utc).abs() <= 12 * 3600,
        }
}

/// Sanitize a single directory or file stem component for media library storage.
pub(crate) fn sanitize_media_component(raw: &str, fallback: &str) -> String {
    let clean: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.' | '(' | ')') {
                c
            } else {
                '_'
            }
        })
        .collect::<String>()
        .replace("..", "__");
    let trimmed = clean.trim_matches(|c| c == '.' || c == ' ' || c == '_');
    let out: String = trimmed.chars().take(100).collect();
    if out.is_empty() {
        fallback.to_string()
    } else {
        out
    }
}

/// Allowed root directories under which Monarr Live TV DVR and VOD files may be written or removed.
pub(crate) fn allowed_livetv_media_roots(engine: &LiveTvEngine) -> Vec<PathBuf> {
    let mut roots = vec![engine.movie_root().clone(), engine.tv_root().clone()];
    if let Some(ref d) = engine.config().dvr_output_dir {
        roots.push(d.clone());
    }
    if let Some(ref d) = engine.config().vod_download_dir {
        roots.push(d.clone());
    }
    roots
}

/// The job path alone is not an ownership record. A failed registration can
/// point at another job's file or an output retained for manual recovery.
pub(crate) async fn remove_registered_output(
    engine: &LiveTvEngine,
    id: &str,
    status: &str,
    output_path: Option<&str>,
) -> Result<bool> {
    let hold = || MonarrError::Policy("Live TV output requires ownership review".into());
    if status != "completed" {
        return Err(hold());
    }
    let path = Path::new(output_path.ok_or_else(hold)?);
    let roots = allowed_livetv_media_roots(engine);
    let root = roots
        .iter()
        .find(|r| path.starts_with(r) && path != r.as_path())
        .ok_or_else(hold)?;
    let owner = format!("livetv:{id}");
    let db = engine.db();
    let item = db.get_catalog_item(&owner).await?.ok_or_else(hold)?;
    if item.metadata_json["source_app"] != "livetv"
        || item.metadata_json["job_id"] != id
        || item.root_path != path
        || db.catalog_item_has_identity_hold(&owner).await?
    {
        return Err(hold());
    }
    let files = db.list_media_files(Some(owner.clone())).await?;
    let [file] = files.as_slice() else {
        return Err(hold());
    };
    if file.path != path
        || db
            .list_media_files_including_superseded(Some(owner.clone()))
            .await?
            .len()
            != 1
    {
        return Err(hold());
    }
    let outcome = monarr_storage::StorageEngine::new(db.clone())
        .delete_catalog_file_under_root(root, file, DeletePolicy::SafeHardlink, false)
        .await?;
    if !outcome.deleted || db.delete_catalog_item(&owner).await? != 1 {
        return Err(hold());
    }
    Ok(true)
}

fn matches_registered_file_identity(meta: &std::fs::Metadata, file: &MediaFileEntry) -> bool {
    if !meta.is_file() || meta.len() == 0 || meta.len() != file.size_bytes {
        return false;
    }
    #[cfg(unix)]
    {
        meta.dev() == file.dev && meta.ino() == file.ino
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Read back the durable DVR completion record, active catalog owner, and on-disk file identity
/// before deleting a raw capture.
pub(crate) async fn verify_dvr_completion_and_ownership(
    engine: &LiveTvEngine,
    rec_id: &str,
    final_path: &Path,
) -> Result<bool> {
    let Some(rec) = engine.db().get_livetv_dvr_recording(rec_id).await? else {
        return Ok(false);
    };
    let final_str = final_path.to_string_lossy();
    if rec.status != "completed"
        || rec.temp_ts_path.is_some()
        || rec.output_path.as_deref() != Some(final_str.as_ref())
    {
        return Ok(false);
    }

    let owner = format!("livetv:{rec_id}");
    let Some(item) = engine.db().get_catalog_item(&owner).await? else {
        return Ok(false);
    };
    if item.metadata_json["source_app"] != "livetv"
        || item.metadata_json["job_id"] != rec_id
        || item.root_path != final_path
        || engine.db().catalog_item_has_identity_hold(&owner).await?
    {
        return Ok(false);
    }

    let files = engine.db().list_media_files(Some(owner)).await?;
    let [file] = files.as_slice() else {
        return Ok(false);
    };
    if file.path != final_path {
        return Ok(false);
    }

    let Ok(meta) = tokio::fs::symlink_metadata(final_path).await else {
        return Ok(false);
    };
    Ok(matches_registered_file_identity(&meta, file))
}

/// Verify `dest` contains no traversal components and resolves inside one of `roots` (both before
/// and after `create_dir_all`), then atomically place `src` into `dest`.
pub(crate) async fn move_file_into_place_under_roots(
    src: &Path,
    dest: &Path,
    roots: &[PathBuf],
) -> Result<()> {
    if dest.as_os_str().to_string_lossy().contains('\0')
        || dest.components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir | std::path::Component::CurDir
            )
        })
    {
        return Err(MonarrError::Policy(
            "destination path contains invalid traversal components".into(),
        ));
    }
    let parent = dest
        .parent()
        .ok_or_else(|| MonarrError::Policy("destination path has no parent directory".into()))?
        .to_path_buf();
    let roots_pre = roots.to_vec();
    let parent_pre = parent.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let mut canon_roots = Vec::new();
        for r in &roots_pre {
            if let Ok(cr) = std::fs::canonicalize(r) {
                canon_roots.push(cr);
            } else if r.is_absolute() {
                canon_roots.push(r.clone());
            }
        }
        if canon_roots.is_empty() {
            return Err(MonarrError::Policy(
                "no allowed media root configured for destination placement".into(),
            ));
        }
        // Walk up to the nearest existing ancestor before creating directories.
        let mut probe = parent_pre.as_path();
        while !probe.exists() {
            match probe.parent() {
                Some(p) => probe = p,
                None => {
                    return Err(MonarrError::Policy(
                        "destination ancestor does not exist under allowed media roots".into(),
                    ))
                }
            }
        }
        let canon_ancestor = std::fs::canonicalize(probe).map_err(|e| {
            MonarrError::Policy(format!("cannot canonicalize destination ancestor: {e}"))
        })?;
        if !canon_roots.iter().any(|r| canon_ancestor.starts_with(r)) {
            // Allow creating the root directory itself only when dest starts lexically under a root.
            if !roots_pre.iter().any(|r| parent_pre.starts_with(r)) {
                return Err(MonarrError::Policy(
                    "destination path escapes allowed media roots".into(),
                ));
            }
        }
        Ok(())
    })
    .await
    .map_err(|e| MonarrError::Internal(format!("validate destination path: {e}")))??;

    tokio::fs::create_dir_all(&parent).await.map_err(|e| {
        MonarrError::Internal(format!("create output dir '{}': {e}", parent.display()))
    })?;

    let roots_post = roots.to_vec();
    let parent_post = parent.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let canon_parent = std::fs::canonicalize(&parent_post)
            .map_err(|e| MonarrError::Policy(format!("cannot canonicalize output dir: {e}")))?;
        let canon_roots: Vec<PathBuf> = roots_post
            .iter()
            .filter_map(|r| std::fs::canonicalize(r).ok())
            .collect();
        if !canon_roots.iter().any(|r| canon_parent.starts_with(r)) {
            return Err(MonarrError::Policy(
                "destination directory resolved outside allowed media roots".into(),
            ));
        }
        Ok(())
    })
    .await
    .map_err(|e| MonarrError::Internal(format!("verify output dir containment: {e}")))??;

    let (src, dest) = (src.to_owned(), dest.to_owned());
    tokio::task::spawn_blocking(move || {
        monarr_storage::StorageEngine::move_staged_exclusive(&src, &dest)
    })
    .await
    .map_err(|e| MonarrError::Internal(format!("publish Live TV output: {e}")))?
}

fn ensure_unique_dest_path(dir: &Path, stem: &str, ext: &str, rec_id: &str) -> PathBuf {
    let candidate = dir.join(format!("{stem}.{ext}"));
    if !candidate.exists() {
        return candidate;
    }
    let short_id = &rec_id[..rec_id.len().min(6)];
    dir.join(format!("{stem} [{short_id}].{ext}"))
}

fn staging_dvr_dir(engine: &LiveTvEngine) -> PathBuf {
    engine.staging_dir().join("dvr")
}

/// Mark interrupted jobs failed, keeping their paths available for manual recovery.
/// Staging can contain the only copy of a broadcast or files owned by another job.
pub(crate) async fn recover_interrupted_dvr_and_vod(engine: &LiveTvEngine) {
    match engine.db().fail_interrupted_livetv_dvr_and_vod_jobs().await {
        Ok(paths) if !paths.is_empty() => {
            warn!(
                count = paths.len(),
                "retained interrupted DVR captures for recovery"
            );
        }
        Ok(_) => {}
        Err(e) => warn!(error = %e, "failed running DVR/VOD startup crash recovery"),
    }
}

/// Publish a completed recording or download to the same local library used by /media.
/// Each job owns a single unmonitored item. A library scan may see the same path later.
pub(crate) async fn register_livetv_output(
    engine: &LiveTvEngine,
    job_id: &str,
    title: &str,
    kind: MediaKind,
    path: &Path,
) -> Result<()> {
    let meta = tokio::fs::symlink_metadata(path)
        .await
        .map_err(|e| MonarrError::Storage(format!("inspect Live TV output: {e}")))?;
    if !meta.is_file() || meta.len() == 0 {
        return Err(MonarrError::Storage(
            "missing or empty Live TV output".into(),
        ));
    }
    let now = Utc::now();
    let item = CatalogItem {
        id: format!("livetv:{job_id}"),
        kind,
        title: title.to_owned(),
        year: None,
        external_id: None,
        monitored: false,
        quality_profile: "default".to_owned(),
        root_path: path.to_path_buf(),
        status: "available".to_owned(),
        metadata_json: json!({
            "source_app": "livetv",
            "job_id": job_id,
            "file_count": 1,
            "size_bytes": meta.len()
        }),
        created_at: now,
        updated_at: now,
    };
    let file = MediaFileEntry::discovered(&item.id, path.to_path_buf(), &meta);
    engine
        .db()
        .register_verified_media(&[item], vec![file])
        .await
}

impl LiveTvEngine {
    pub async fn livetv_dvr_list_recordings(&self, query: Value) -> Result<Value> {
        let status = opt_nonempty_str(query.get("status"));
        let items = self
            .db
            .list_livetv_dvr_recordings(status.as_deref())
            .await?;
        Ok(json!({ "items": items }))
    }

    pub async fn livetv_dvr_schedule_recording(&self, req: Value) -> Result<Value> {
        self.schedule_dvr_recording_inner(req, true).await
    }

    pub(super) async fn schedule_dvr_recording_inner(
        &self,
        req: Value,
        launch_if_due: bool,
    ) -> Result<Value> {
        let now = Utc::now().timestamp();
        let record_now = req
            .get("record_now")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let programme_id = req.get("programme_id").and_then(Value::as_i64);

        let mut channel_id = opt_nonempty_str(req.get("channel_id"));
        let mut title = opt_nonempty_str(req.get("title"));
        let mut subtitle = opt_nonempty_str(req.get("subtitle"));
        let mut category = opt_nonempty_str(req.get("category"));
        let mut start_utc = req.get("start_utc").and_then(Value::as_i64);
        let mut stop_utc = req.get("stop_utc").and_then(Value::as_i64);
        let mut kind = if record_now {
            "manual".to_string()
        } else if programme_id.is_some() {
            "epg".to_string()
        } else {
            "manual".to_string()
        };

        if let Some(pid) = programme_id {
            let prog = self
                .db
                .get_livetv_epg_programme_by_id(pid)
                .await?
                .ok_or_else(|| MonarrError::NotFound(format!("EPG programme '{pid}' not found")))?;
            if channel_id.is_none() {
                let channels = self.db.list_livetv_channels_all().await?;
                channel_id = channels
                    .into_iter()
                    .find(|c| {
                        c.enabled
                            && c.epg_channel_id.as_deref() == Some(prog.epg_channel_id.as_str())
                    })
                    .map(|c| c.id);
            }
            if title.is_none() {
                title = Some(prog.title);
            }
            if subtitle.is_none() {
                subtitle = prog.subtitle;
            }
            if category.is_none() {
                category = prog.category;
            }
            if start_utc.is_none() {
                start_utc = Some(prog.start_utc);
            }
            if stop_utc.is_none() {
                stop_utc = Some(prog.stop_utc);
            }
            kind = "epg".to_string();
        }

        let cid = channel_id
            .ok_or_else(|| MonarrError::Parse("missing channel_id for DVR recording".into()))?;
        let channel = self
            .db
            .get_livetv_channel(&cid)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("channel '{cid}' not found")))?;
        if !channel.enabled {
            return Err(MonarrError::Policy(
                "cannot schedule DVR on disabled channel".into(),
            ));
        }

        let (eff_start, eff_stop, default_pre, default_post) = if record_now {
            let duration_mins = req
                .get("duration_mins")
                .and_then(Value::as_i64)
                .unwrap_or(60)
                .clamp(1, 720);
            (now, now + duration_mins * 60, 0, 0)
        } else {
            let s = start_utc.ok_or_else(|| MonarrError::Parse("missing start_utc".into()))?;
            let e = stop_utc.ok_or_else(|| MonarrError::Parse("missing stop_utc".into()))?;
            (
                s,
                e,
                self.cfg.dvr_default_pre_pad_mins,
                self.cfg.dvr_default_post_pad_mins,
            )
        };

        let pre_pad_mins = req
            .get("pre_pad_mins")
            .and_then(Value::as_i64)
            .unwrap_or(default_pre)
            .clamp(0, 60);
        let post_pad_mins = req
            .get("post_pad_mins")
            .and_then(Value::as_i64)
            .unwrap_or(default_post)
            .clamp(0, 60);

        if eff_stop <= eff_start {
            return Err(MonarrError::Parse(
                "stop_utc must be after start_utc".into(),
            ));
        }
        if eff_stop + post_pad_mins * 60 <= now {
            return Err(MonarrError::Parse("programme already ended".into()));
        }

        let target_kind = parse_target_kind(req.get("target_kind"));

        let rec_title = title.unwrap_or_else(|| format!("{} Live Recording", channel.name));
        let existing = self.db.list_livetv_dvr_dedupe_recordings(now).await?;
        if let Some(mut matched) = existing.into_iter().find(|r| {
            if r.channel_id != channel.id || !is_active_or_scheduled_status(&r.status) {
                return false;
            }
            if programme_id.is_some() && r.epg_programme_id == programme_id {
                return true;
            }
            // Deduplicate against unpadded core interval so padded back-to-back shows both record.
            windows_overlap(r.start_utc, r.stop_utc, eff_start, eff_stop) && r.title == rec_title
        }) {
            if matched.status == "scheduled" && !is_dvr_job_active(&matched.id) {
                let is_same_job = (programme_id.is_some()
                    && matched.epg_programme_id == programme_id)
                    || matched.title == rec_title;
                if is_same_job
                    && (matched.start_utc != eff_start
                        || matched.stop_utc != eff_stop
                        || matched.pre_pad_mins != pre_pad_mins
                        || matched.post_pad_mins != post_pad_mins
                        || matched.title != rec_title
                        || matched.subtitle != subtitle
                        || matched.category != category)
                {
                    matched.epg_programme_id = programme_id.or(matched.epg_programme_id);
                    matched.title = rec_title;
                    matched.subtitle = subtitle;
                    matched.category = category;
                    matched.start_utc = eff_start;
                    matched.stop_utc = eff_stop;
                    matched.pre_pad_mins = pre_pad_mins;
                    matched.post_pad_mins = post_pad_mins;
                    matched.updated_at = Utc::now().to_rfc3339();
                    self.db.upsert_livetv_dvr_recording(&matched).await?;
                }
            }
            if launch_if_due
                && matched.status == "scheduled"
                && now >= matched.start_utc - matched.pre_pad_mins * 60
            {
                self.launch_due_dvr_recordings().await;
            }
            let refreshed = self
                .db
                .get_livetv_dvr_recording(&matched.id)
                .await?
                .unwrap_or(matched);
            return Ok(
                serde_json::to_value(&refreshed).unwrap_or_else(|_| json!({ "id": refreshed.id }))
            );
        }

        let now_str = Utc::now().to_rfc3339();
        let row = LiveTvDvrRecordingRow {
            id: format!("dvr-{}", &Uuid::new_v4().simple().to_string()[..12]),
            channel_id: channel.id.clone(),
            channel_name: channel.name.clone(),
            epg_programme_id: programme_id,
            rule_id: None,
            title: rec_title,
            subtitle,
            category,
            kind,
            target_kind,
            start_utc: eff_start,
            stop_utc: eff_stop,
            pre_pad_mins,
            post_pad_mins,
            status: "scheduled".into(),
            temp_ts_path: None,
            output_path: None,
            bytes_written: 0,
            error_msg: None,
            created_at: now_str.clone(),
            updated_at: now_str,
        };
        self.db.upsert_livetv_dvr_recording(&row).await?;

        // Launch immediately if capture window is already open (e.g. `record_now` or started).
        if launch_if_due && now >= row.start_utc - row.pre_pad_mins * 60 {
            self.launch_due_dvr_recordings().await;
        }

        let refreshed = self
            .db
            .get_livetv_dvr_recording(&row.id)
            .await?
            .unwrap_or(row);
        Ok(serde_json::to_value(&refreshed).unwrap_or_else(|_| json!({ "id": refreshed.id })))
    }

    pub async fn livetv_dvr_stop_recording(&self, id: &str) -> Result<Value> {
        let rec = self
            .db
            .get_livetv_dvr_recording(id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("DVR recording '{id}' not found")))?;

        let tok_opt = {
            ACTIVE_DVR_STATE
                .lock()
                .ok()
                .and_then(|g| g.jobs.get(id).cloned())
        };
        if let Some(tok) = tok_opt {
            tok.cancel();
            return Ok(json!({ "stopped": true, "id": id, "was_active": true }));
        }
        if rec.status == "scheduled" {
            self.db
                .update_livetv_dvr_recording_progress(
                    id,
                    "cancelled",
                    None,
                    None,
                    rec.bytes_written,
                    None,
                )
                .await?;
            return Ok(json!({ "stopped": true, "id": id, "was_active": false }));
        }
        Ok(json!({ "stopped": false, "id": id, "status": rec.status }))
    }

    pub async fn livetv_dvr_delete_recording(&self, id: &str, delete_file: bool) -> Result<Value> {
        self.livetv_dvr_delete_recording_with_options(id, delete_file, false)
            .await
    }

    pub async fn livetv_dvr_delete_recording_with_options(
        &self,
        id: &str,
        delete_file: bool,
        discard_partial: bool,
    ) -> Result<Value> {
        let rec = self
            .db
            .get_livetv_dvr_recording(id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("DVR recording '{id}' not found")))?;

        if is_dvr_job_active(id) {
            return Err(MonarrError::Policy(
                "stop the recording and wait for remux to finish before deleting it".into(),
            ));
        }

        // A raw capture has no verified catalog identity. Preserve it on
        // failed remux or registration unless the caller explicitly sets `discard_partial`.
        let deleted_file = if let Some(ref ts_str) = rec.temp_ts_path {
            if discard_partial && rec.status != "completed" {
                let stage_dir = staging_dvr_dir(self);
                let ts_path = PathBuf::from(ts_str);
                let allowed = match (
                    std::fs::canonicalize(&stage_dir),
                    std::fs::canonicalize(&ts_path),
                ) {
                    (Ok(cs), Ok(ct)) => ct.starts_with(&cs) && ct.is_file(),
                    _ => false,
                };
                if allowed {
                    tokio::fs::remove_file(&ts_path).await.is_ok()
                } else {
                    false
                }
            } else if delete_file {
                return Err(MonarrError::Policy(
                    "DVR capture retained for recovery".into(),
                ));
            } else {
                false
            }
        } else if delete_file && (rec.output_path.is_some() || rec.status == "completed") {
            remove_registered_output(self, id, &rec.status, rec.output_path.as_deref()).await?
        } else {
            false
        };
        let deleted = self.db.delete_livetv_dvr_recording(id).await?;
        Ok(json!({ "deleted": deleted, "deleted_file": deleted_file }))
    }

    pub async fn livetv_dvr_list_rules(&self) -> Result<Value> {
        let items = self.db.list_livetv_dvr_rules().await?;
        Ok(json!({ "items": items }))
    }

    pub async fn livetv_dvr_upsert_rule(&self, req: Value) -> Result<Value> {
        let id = opt_nonempty_str(req.get("id"))
            .unwrap_or_else(|| format!("dvrr-{}", &Uuid::new_v4().simple().to_string()[..12]));
        let existing = self
            .db
            .list_livetv_dvr_rules()
            .await?
            .into_iter()
            .find(|r| r.id == id);

        let name = opt_nonempty_str(req.get("name"))
            .or_else(|| existing.as_ref().map(|e| e.name.clone()))
            .ok_or_else(|| MonarrError::Parse("missing rule name".into()))?;
        let title_regex = opt_nonempty_str(req.get("title_regex"))
            .or_else(|| existing.as_ref().map(|e| e.title_regex.clone()))
            .ok_or_else(|| MonarrError::Parse("missing title_regex".into()))?;
        RegexBuilder::new(&title_regex)
            .case_insensitive(true)
            .size_limit(256 * 1024)
            .build()
            .map_err(|e| MonarrError::Parse(format!("invalid title_regex '{title_regex}': {e}")))?;

        let channel_id = if req.get("channel_id").is_some() {
            opt_nonempty_str(req.get("channel_id"))
        } else {
            existing.as_ref().and_then(|e| e.channel_id.clone())
        };
        if let Some(ref cid) = channel_id {
            if self.db.get_livetv_channel(cid).await?.is_none() {
                return Err(MonarrError::NotFound(format!("channel '{cid}' not found")));
            }
        }

        let target_kind = if req.get("target_kind").is_some() {
            parse_target_kind(req.get("target_kind"))
        } else {
            existing
                .as_ref()
                .map(|e| e.target_kind.clone())
                .unwrap_or_else(|| "tv".into())
        };

        let category_filter = if req.get("category_filter").is_some() {
            opt_nonempty_str(req.get("category_filter"))
        } else {
            existing.as_ref().and_then(|e| e.category_filter.clone())
        };

        let now = Utc::now().to_rfc3339();
        let row = LiveTvDvrRuleRow {
            id,
            name,
            enabled: req
                .get("enabled")
                .and_then(Value::as_bool)
                .or_else(|| existing.as_ref().map(|e| e.enabled))
                .unwrap_or(true),
            channel_id,
            title_regex,
            category_filter,
            pre_pad_mins: req
                .get("pre_pad_mins")
                .and_then(Value::as_i64)
                .or_else(|| existing.as_ref().map(|e| e.pre_pad_mins))
                .unwrap_or(self.cfg.dvr_default_pre_pad_mins)
                .clamp(0, 60),
            post_pad_mins: req
                .get("post_pad_mins")
                .and_then(Value::as_i64)
                .or_else(|| existing.as_ref().map(|e| e.post_pad_mins))
                .unwrap_or(self.cfg.dvr_default_post_pad_mins)
                .clamp(0, 60),
            target_kind,
            keep_latest_n: req
                .get("keep_latest_n")
                .and_then(Value::as_i64)
                .or_else(|| existing.as_ref().map(|e| e.keep_latest_n))
                .unwrap_or(0)
                .clamp(0, 500),
            created_at: existing
                .as_ref()
                .map(|e| e.created_at.clone())
                .unwrap_or_else(|| now.clone()),
            updated_at: now,
        };
        self.db.upsert_livetv_dvr_rule(&row).await?;
        Ok(serde_json::to_value(&row).unwrap_or_else(|_| json!({ "id": row.id })))
    }

    pub async fn livetv_dvr_delete_rule(&self, id: &str) -> Result<Value> {
        let deleted = self.db.delete_livetv_dvr_rule(id).await?;
        Ok(json!({ "deleted": deleted }))
    }

    /// Recover a failed/interrupted DVR recording from its retained `.ts` capture or staged output.
    pub async fn livetv_dvr_recover_recording(&self, id: &str) -> Result<Value> {
        {
            let mut g = ACTIVE_DVR_STATE
                .lock()
                .map_err(|_| MonarrError::Internal("active DVR lock poisoned".into()))?;
            if g.jobs.contains_key(id) {
                return Err(MonarrError::Policy(
                    "DVR recording is currently active".into(),
                ));
            }
            g.jobs.insert(id.to_string(), CancellationToken::new());
        }
        let _guard = ActiveDvrGuard(id.to_string());

        let mut rec = self
            .db
            .get_livetv_dvr_recording(id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("DVR recording '{id}' not found")))?;
        if rec.status != "failed" {
            return Err(MonarrError::Policy(format!(
                "DVR recording '{id}' in status '{}' cannot be recovered",
                rec.status
            )));
        }

        let ts_str = rec.temp_ts_path.clone().ok_or_else(|| {
            MonarrError::Storage("no retained DVR capture path for recovery".into())
        })?;
        let temp_ts = PathBuf::from(&ts_str);
        let ts_meta = tokio::fs::symlink_metadata(&temp_ts)
            .await
            .map_err(|e| MonarrError::Storage(format!("retained DVR capture unavailable: {e}")))?;
        if !ts_meta.is_file() || ts_meta.len() == 0 {
            return Err(MonarrError::Storage(
                "retained DVR capture is missing or empty".into(),
            ));
        }
        if rec.bytes_written > 0 && ts_meta.len() < rec.bytes_written as u64 {
            return Err(MonarrError::Storage(
                "retained DVR capture is truncated or mismatched".into(),
            ));
        }

        let kind = if rec.target_kind == "movie" {
            MediaKind::Movie
        } else {
            MediaKind::Tv
        };
        let app_cancel = DvrCancelTokens {
            app: CancellationToken::new(),
            lifecycle: self.dvr_tasks().child_token(),
        };

        let outcome: Result<(PathBuf, i64)> = if let Some(ref existing_out) = rec.output_path {
            let existing_path = PathBuf::from(existing_out);
            match tokio::fs::symlink_metadata(&existing_path).await {
                Ok(meta) if meta.is_file() && meta.len() > 0 => {
                    let bytes = i64::try_from(meta.len()).unwrap_or(i64::MAX);
                    register_livetv_output(self, &rec.id, &rec.title, kind, &existing_path)
                        .await
                        .map(|()| (existing_path, bytes))
                }
                _ => {
                    let ch_name = self
                        .db
                        .get_livetv_channel(&rec.channel_id)
                        .await?
                        .map(|c| c.name)
                        .unwrap_or_else(|| rec.channel_name.clone());
                    let captured_bytes = i64::try_from(ts_meta.len()).unwrap_or(i64::MAX);
                    match remux_and_publish_dvr(
                        self,
                        &rec,
                        &ch_name,
                        &temp_ts,
                        captured_bytes,
                        &app_cancel,
                    )
                    .await
                    {
                        Ok((path, bytes)) => {
                            rec.output_path = Some(path.to_string_lossy().into_owned());
                            register_livetv_output(self, &rec.id, &rec.title, kind, &path)
                                .await
                                .map(|()| (path, bytes))
                        }
                        Err(e) => Err(e),
                    }
                }
            }
        } else {
            let ch_name = self
                .db
                .get_livetv_channel(&rec.channel_id)
                .await?
                .map(|c| c.name)
                .unwrap_or_else(|| rec.channel_name.clone());
            let captured_bytes = i64::try_from(ts_meta.len()).unwrap_or(i64::MAX);
            match remux_and_publish_dvr(self, &rec, &ch_name, &temp_ts, captured_bytes, &app_cancel)
                .await
            {
                Ok((path, bytes)) => {
                    rec.output_path = Some(path.to_string_lossy().into_owned());
                    register_livetv_output(self, &rec.id, &rec.title, kind, &path)
                        .await
                        .map(|()| (path, bytes))
                }
                Err(e) => Err(e),
            }
        };

        rec.updated_at = Utc::now().to_rfc3339();
        match outcome {
            Ok((final_path, final_bytes)) => {
                let final_str = final_path.to_string_lossy().into_owned();
                rec.status = "completed".into();
                rec.temp_ts_path = None;
                rec.bytes_written = final_bytes;
                rec.error_msg = None;
                self.db.upsert_livetv_dvr_recording(&rec).await?;
                finalize_verified_dvr_completion(self, &rec, &final_path, &temp_ts).await;
                self.events.publish(MonarrEvent::LiveTvDvrCompleted {
                    recording_id: rec.id.clone(),
                    title: rec.title.clone(),
                    target_kind: rec.target_kind.clone(),
                    output_path: final_str,
                    at: Utc::now(),
                });
                serde_json::to_value(&rec).map_err(|e| MonarrError::Internal(e.to_string()))
            }
            Err(err) => {
                rec.status = "failed".into();
                rec.error_msg = Some(err.to_string());
                if let Err(e) = self.db.upsert_livetv_dvr_recording(&rec).await {
                    warn!(recording_id = %rec.id, error = %e, "could not save failed DVR recovery state");
                }
                Err(err)
            }
        }
    }

    /// Periodic 15-second DVR scheduler: evaluates recurring EPG rules and starts due captures.
    pub(crate) async fn run_dvr_tick(&self, app_cancel: &CancellationToken) {
        self.evaluate_dvr_rules().await;
        self.launch_due_dvr_recordings_with_cancel(app_cancel).await;
    }

    async fn evaluate_dvr_rules(&self) {
        let Ok(rules) = self.db.list_livetv_dvr_rules().await else {
            return;
        };
        let active_rules: Vec<LiveTvDvrRuleRow> = rules.into_iter().filter(|r| r.enabled).collect();
        let now = Utc::now().timestamp();
        // Without this list every programme would look unscheduled and be recorded again.
        let Ok(mut existing) = self.db.list_livetv_dvr_dedupe_recordings(now).await else {
            return;
        };

        let Ok(all_channels) = self.db.list_livetv_channels_all().await else {
            return;
        };
        // Without rules, only recordings that lost their programme need the guide.
        let none_superseded = HashSet::new();
        let enabled_channels: Vec<LiveTvChannelRow> = all_channels
            .into_iter()
            .filter(|c| {
                c.enabled
                    && (!active_rules.is_empty()
                        || existing.iter().any(|r| {
                            r.channel_id == c.id && lost_its_programme(r, &none_superseded)
                        }))
            })
            .collect();
        if enabled_channels.is_empty() {
            return;
        }

        let import_running = || self.admission.snapshot().livetv_epg_import_available == 0;
        let mut guide_changing = import_running();
        let Ok(progs) = resolve_programmes_for_channels(
            &self.db,
            &enabled_channels,
            now,
            now + 48 * 3600,
            5000,
        )
        .await
        else {
            return;
        };
        guide_changing |= import_running();

        let superseded = superseded_programmes(&progs);
        self.rematch_lost_recordings(&progs, &superseded, &mut existing, now)
            .await;

        let ch_map: HashMap<&str, &LiveTvChannelRow> = enabled_channels
            .iter()
            .map(|c| (c.id.as_str(), c))
            .collect();

        // Prune stale regex cache entries and build O(1) dedupe index once per tick.
        // Placeholder blocks all have epg_programme_id == Some(0); include start_utc only for them.
        self.dvr_tasks.prune_rule_regex_cache(&active_rules);
        let dedupe_key = |channel_id: &str, prog_id: Option<i64>, start_utc: i64| {
            prog_id.map(|pid| {
                (
                    channel_id.to_string(),
                    pid,
                    if pid > 0 { 0 } else { start_utc },
                )
            })
        };
        let mut existing_by_prog: HashMap<(String, i64, i64), usize> =
            HashMap::with_capacity(existing.len());
        let mut existing_by_channel: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, r) in existing.iter().enumerate() {
            if let Some(k) = dedupe_key(&r.channel_id, r.epg_programme_id, r.start_utc) {
                existing_by_prog.entry(k).or_insert(i);
            }
            existing_by_channel
                .entry(r.channel_id.clone())
                .or_default()
                .push(i);
        }
        // Pre-lowercase programme categories once per programme rather than per (rule, programme).
        let progs_cat_lower: HashMap<&str, Vec<Option<String>>> = progs
            .iter()
            .map(|(cid, list)| {
                let cats = list
                    .iter()
                    .map(|p| p.category.as_deref().map(|c| c.to_ascii_lowercase()))
                    .collect();
                (cid.as_str(), cats)
            })
            .collect();

        let mut created = 0usize;
        for rule in &active_rules {
            let Some(re) = self
                .dvr_tasks
                .get_or_compile_rule_regex(&rule.id, &rule.title_regex)
            else {
                continue;
            };
            let cat_filter = rule
                .category_filter
                .as_deref()
                .map(|c| c.trim().to_ascii_lowercase())
                .filter(|c| !c.is_empty());

            for (cid, list) in &progs {
                if rule.channel_id.as_deref().is_some_and(|rc| rc != cid) {
                    continue;
                }
                let Some(ch) = ch_map.get(cid.as_str()) else {
                    continue;
                };
                let cat_list = progs_cat_lower.get(cid.as_str());
                for (p_idx, p) in list.iter().enumerate() {
                    if p.stop_utc <= now || superseded.contains(&p.id) || !re.is_match(&p.title) {
                        continue;
                    }
                    if let Some(ref cf) = cat_filter {
                        let matches_cat = cat_list
                            .and_then(|v| v.get(p_idx))
                            .and_then(|c| c.as_deref())
                            .is_some_and(|c| c.contains(cf));
                        if !matches_cat {
                            continue;
                        }
                    }
                    let p_key = (cid.clone(), p.id, if p.id > 0 { 0 } else { p.start_utc });
                    if let Some(&idx) = existing_by_prog.get(&p_key) {
                        let r = &mut existing[idx];
                        if follows_guide(r) {
                            let old_key =
                                dedupe_key(&r.channel_id, r.epg_programme_id, r.start_utc);
                            self.follow_programme(r, p).await;
                            let new_key =
                                dedupe_key(&r.channel_id, r.epg_programme_id, r.start_utc);
                            if old_key != new_key {
                                if let Some(ok) = old_key {
                                    if existing_by_prog.get(&ok) == Some(&idx) {
                                        existing_by_prog.remove(&ok);
                                    }
                                }
                                if let Some(nk) = new_key {
                                    existing_by_prog.entry(nk).or_insert(idx);
                                }
                            }
                        }
                        continue;
                    }
                    // Deduplicate on unpadded core programme interval so padded back-to-back episodes both schedule.
                    let ch_indices = existing_by_channel.get(cid.as_str());
                    let overlapping: Vec<usize> = ch_indices
                        .map(|idxs| {
                            idxs.iter()
                                .copied()
                                .filter(|&i| {
                                    let r = &existing[i];
                                    (is_active_or_scheduled_status(&r.status)
                                        || r.epg_programme_id
                                            .is_some_and(|id| superseded.contains(&id)))
                                        && windows_overlap(
                                            r.start_utc,
                                            r.stop_utc,
                                            p.start_utc,
                                            p.stop_utc,
                                        )
                                        && (r.rule_id.as_deref() == Some(rule.id.as_str())
                                            || r.title == p.title)
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    if !overlapping.is_empty() {
                        // Covered already. Only a recording that lost its own programme moves here.
                        if let Some(i) = overlapping
                            .into_iter()
                            .filter(|&i| lost_its_programme(&existing[i], &superseded))
                            .min_by_key(|&i| existing[i].start_utc)
                        {
                            let old_key = dedupe_key(
                                &existing[i].channel_id,
                                existing[i].epg_programme_id,
                                existing[i].start_utc,
                            );
                            self.follow_programme(&mut existing[i], p).await;
                            let new_key = dedupe_key(
                                &existing[i].channel_id,
                                existing[i].epg_programme_id,
                                existing[i].start_utc,
                            );
                            if old_key != new_key {
                                if let Some(ok) = old_key {
                                    if existing_by_prog.get(&ok) == Some(&i) {
                                        existing_by_prog.remove(&ok);
                                    }
                                }
                                if let Some(nk) = new_key {
                                    existing_by_prog.entry(nk).or_insert(i);
                                }
                            }
                        }
                        continue;
                    }
                    // An import adds a moved show before it removes the old entry, so this may be
                    // one that is scheduled already. The next tick after the import decides.
                    if guide_changing
                        && p.id > 0
                        && ch_indices.is_some_and(|idxs| {
                            idxs.iter().any(|&i| {
                                let r = &existing[i];
                                r.status == "scheduled" && is_same_show_moved(r, p)
                            })
                        })
                    {
                        continue;
                    }
                    let now_str = Utc::now().to_rfc3339();
                    let row = LiveTvDvrRecordingRow {
                        id: format!("dvr-{}", &Uuid::new_v4().simple().to_string()[..12]),
                        channel_id: cid.clone(),
                        channel_name: ch.name.clone(),
                        epg_programme_id: Some(p.id),
                        rule_id: Some(rule.id.clone()),
                        title: p.title.clone(),
                        subtitle: p.subtitle.clone(),
                        category: p.category.clone(),
                        kind: "rule".into(),
                        target_kind: rule.target_kind.clone(),
                        start_utc: p.start_utc,
                        stop_utc: p.stop_utc,
                        pre_pad_mins: rule.pre_pad_mins,
                        post_pad_mins: rule.post_pad_mins,
                        status: "scheduled".into(),
                        temp_ts_path: None,
                        output_path: None,
                        bytes_written: 0,
                        error_msg: None,
                        created_at: now_str.clone(),
                        updated_at: now_str,
                    };
                    if self.db.upsert_livetv_dvr_recording(&row).await.is_ok() {
                        let new_idx = existing.len();
                        if let Some(k) =
                            dedupe_key(&row.channel_id, row.epg_programme_id, row.start_utc)
                        {
                            existing_by_prog.entry(k).or_insert(new_idx);
                        }
                        existing_by_channel
                            .entry(row.channel_id.clone())
                            .or_default()
                            .push(new_idx);
                        existing.push(row);
                        created += 1;
                    }
                    if created >= 50 {
                        return;
                    }
                }
            }
        }
    }

    /// Move scheduled recordings whose guide row is gone to the row that now carries their show.
    /// Rows that overlap the old time win over rows at another time, and every row is used once.
    async fn rematch_lost_recordings(
        &self,
        guide: &HashMap<String, Vec<LiveTvEpgProgrammeRow>>,
        superseded: &HashSet<i64>,
        existing: &mut [LiveTvDvrRecordingRow],
        now: i64,
    ) {
        for overlapping in [true, false] {
            let mut lost: Vec<usize> = (0..existing.len())
                .filter(|&i| lost_its_programme(&existing[i], superseded))
                .collect();
            lost.sort_by_key(|&i| existing[i].start_utc);
            for i in lost {
                let r = &existing[i];
                let target = guide
                    .get(&r.channel_id)
                    .into_iter()
                    .flatten()
                    .filter(|p| {
                        let same_show = if overlapping {
                            r.title == p.title
                                && windows_overlap(r.start_utc, r.stop_utc, p.start_utc, p.stop_utc)
                        } else {
                            is_same_show_moved(r, p)
                        };
                        same_show
                            && p.id > 0
                            && p.stop_utc > now
                            && !superseded.contains(&p.id)
                            && !existing.iter().any(|o| {
                                o.channel_id == r.channel_id && o.epg_programme_id == Some(p.id)
                            })
                    })
                    .min_by_key(|p| {
                        if overlapping {
                            p.start_utc
                        } else {
                            (p.start_utc - r.start_utc).abs()
                        }
                    });
                if let Some(p) = target {
                    self.follow_programme(&mut existing[i], p).await;
                }
            }
        }
    }

    async fn follow_programme(&self, r: &mut LiveTvDvrRecordingRow, p: &LiveTvEpgProgrammeRow) {
        if r.start_utc == p.start_utc
            && r.stop_utc == p.stop_utc
            && r.title == p.title
            && r.subtitle == p.subtitle
            && r.category == p.category
            && r.epg_programme_id == Some(p.id)
        {
            return;
        }
        r.epg_programme_id = Some(p.id);
        r.title = p.title.clone();
        r.subtitle = p.subtitle.clone();
        r.category = p.category.clone();
        r.start_utc = p.start_utc;
        r.stop_utc = p.stop_utc;
        r.updated_at = Utc::now().to_rfc3339();
        let _ = self.db.upsert_livetv_dvr_recording(r).await;
    }

    async fn launch_due_dvr_recordings(&self) {
        let cancel = self.dvr_tasks().child_token();
        self.launch_due_dvr_recordings_with_cancel(&cancel).await;
    }

    pub(crate) async fn launch_due_dvr_recordings_with_cancel(
        &self,
        app_cancel: &CancellationToken,
    ) {
        let _ = self
            .launch_due_dvr_recordings_with_calendar(app_cancel, None)
            .await;
    }

    pub(super) async fn launch_due_dvr_recordings_with_calendar(
        &self,
        app_cancel: &CancellationToken,
        calendar: Option<&monarr_core::sports::SportsCalendar>,
    ) -> sports::SportsLaunchReport {
        let mut report = sports::SportsLaunchReport::default();
        if app_cancel.is_cancelled() || self.dvr_tasks().is_cancelled() {
            return report;
        }
        let now = Utc::now().timestamp();
        let Ok(scheduled) = self.db.list_due_livetv_dvr_recordings(now).await else {
            return report;
        };
        let has_sports_markers = scheduled.iter().any(sports::is_sports_marker_recording);
        let persisted_calendar = if calendar.is_none() && has_sports_markers {
            self.load_persisted_sports_calendar_for_launch().await
        } else {
            None
        };
        let active_calendar = calendar.or(persisted_calendar.as_ref());
        let all_recordings = if active_calendar.is_some() && has_sports_markers {
            self.db
                .list_all_livetv_dvr_recordings()
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        for rec in scheduled {
            if app_cancel.is_cancelled() || self.dvr_tasks().is_cancelled() {
                return report;
            }
            let win_stop = rec.stop_utc + rec.post_pad_mins * 60;
            if now >= win_stop {
                let _ = self
                    .db
                    .update_livetv_dvr_recording_progress(
                        &rec.id,
                        "failed",
                        None,
                        None,
                        rec.bytes_written,
                        Some("missed scheduled broadcast window".into()),
                    )
                    .await;
                continue;
            }
            if let Some(admission) =
                sports::validate_sports_launch_admission(&rec, active_calendar, &all_recordings)
            {
                if matches!(admission, sports::SportsLaunchAdmission::Held { .. }) {
                    warn!(
                        recording_id = %rec.id,
                        ?admission,
                        "holding due sports-marker DVR recording before tuner allocation"
                    );
                    report.held_sports_recordings.push(admission);
                    continue;
                }
            }
            if is_dvr_job_active(&rec.id) || self.waits_for_dvr_tuner(&rec).await.unwrap_or(false) {
                continue;
            }
            let (user_stop, job_guard, capture_guard) = {
                let Ok(mut g) = ACTIVE_DVR_STATE.lock() else {
                    continue;
                };
                if g.jobs.contains_key(&rec.id) {
                    continue;
                }
                if let Some(holder) = g.capturing_channels.get(&rec.channel_id).cloned() {
                    g.yield_requested.insert(holder, Instant::now());
                    continue;
                }
                let tok = CancellationToken::new();
                g.jobs.insert(rec.id.clone(), tok.clone());
                g.capturing_channels
                    .insert(rec.channel_id.clone(), rec.id.clone());
                (
                    tok,
                    ActiveDvrGuard(rec.id.clone()),
                    ActiveChannelCaptureGuard {
                        channel_id: rec.channel_id.clone(),
                        rec_id: rec.id.clone(),
                    },
                )
            };

            let Ok(Some(fresh)) = self.db.get_livetv_dvr_recording(&rec.id).await else {
                continue;
            };
            if fresh.status != "scheduled" {
                continue;
            }
            if user_stop.is_cancelled() {
                let _ = self
                    .db
                    .update_livetv_dvr_recording_progress(
                        &fresh.id,
                        "cancelled",
                        None,
                        None,
                        fresh.bytes_written,
                        None,
                    )
                    .await;
                continue;
            }
            if app_cancel.is_cancelled() || self.dvr_tasks().is_cancelled() {
                return report;
            }
            let is_sports_marker = sports::is_sports_marker_recording(&fresh);
            let refreshed_persisted = if calendar.is_none() && is_sports_marker {
                self.load_persisted_sports_calendar_for_launch().await
            } else {
                None
            };
            let refreshed_calendar = calendar.or(refreshed_persisted.as_ref());
            let refreshed_all =
                if calendar.is_none() && is_sports_marker && refreshed_calendar.is_some() {
                    Some(
                        self.db
                            .list_all_livetv_dvr_recordings()
                            .await
                            .unwrap_or_default(),
                    )
                } else {
                    None
                };
            if let Some(admission) = sports::validate_sports_launch_admission(
                &fresh,
                refreshed_calendar,
                refreshed_all.as_deref().unwrap_or(&all_recordings),
            ) {
                if matches!(admission, sports::SportsLaunchAdmission::Held { .. }) {
                    warn!(
                        recording_id = %fresh.id,
                        ?admission,
                        "holding due sports-marker DVR recording after DB refresh"
                    );
                    report.held_sports_recordings.push(admission);
                    continue;
                }
            }

            let staging = staging_dvr_dir(self);
            let temp_ts = staging.join(format!("{}.ts", fresh.id));
            if let Err(e) = self
                .db
                .update_livetv_dvr_recording_progress(
                    &fresh.id,
                    "recording",
                    Some(temp_ts.to_string_lossy().into_owned()),
                    None,
                    0,
                    None,
                )
                .await
            {
                warn!(error = %e, "could not persist DVR capture location");
                continue;
            }

            let eng = self.clone();
            let app_tok = app_cancel.child_token();
            let rec_id = fresh.id.clone();
            let prev_bytes = fresh.bytes_written;
            if !self
                .dvr_tasks()
                .try_spawn(app_cancel, move |lifecycle_tok| async move {
                    execute_dvr_recording(
                        eng,
                        fresh,
                        temp_ts,
                        user_stop,
                        DvrCancelTokens {
                            app: app_tok,
                            lifecycle: lifecycle_tok,
                        },
                        job_guard,
                        capture_guard,
                    )
                    .await;
                })
            {
                let _ = self
                    .db
                    .update_livetv_dvr_recording_progress(
                        &rec_id,
                        "scheduled",
                        None,
                        None,
                        prev_bytes,
                        None,
                    )
                    .await;
                return report;
            }
            report.launched_recording_ids.push(rec_id);
        }
        report
    }

    /// Enabled sources a channel can be recorded from, with their connection limits.
    async fn dvr_channel_sources(&self, channel_id: &str) -> Result<Vec<(LiveTvSourceRow, usize)>> {
        let mut out: Vec<(LiveTvSourceRow, usize)> = Vec::new();
        for b in self
            .db
            .list_livetv_channel_bound_streams(channel_id)
            .await?
        {
            if !b.binding.enabled || out.iter().any(|(s, _)| s.id == b.stream.source_id) {
                continue;
            }
            if let Some(src) = self.db.get_livetv_source(&b.stream.source_id).await? {
                if src.enabled {
                    let max_conns = usize::try_from(src.max_connections.max(1)).unwrap_or(1);
                    out.push((src, max_conns));
                }
            }
        }
        Ok(out)
    }

    /// Wait briefly for a session that was told to stop to release its upstream slot.
    async fn wait_for_provider_slot(&self, source_id: &str, max_conns: usize) -> bool {
        for _ in 0..15 {
            if self.hub().has_available_provider_slot(source_id, max_conns) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        self.hub().has_available_provider_slot(source_id, max_conns)
    }

    /// Whether `rec` has to wait because other recordings hold every upstream slot it could use.
    /// The one that ends first is asked to give up its post-padding.
    async fn waits_for_dvr_tuner(&self, rec: &LiveTvDvrRecordingRow) -> Result<bool> {
        let Some(channel) = self.db.get_livetv_channel(&rec.channel_id).await? else {
            return Ok(false);
        };
        let profile = resolve_buffered_ts_profile(self, &channel).await?;
        if self
            .hub()
            .has_active_session(&channel.id, &profile.id)
            .await
        {
            return Ok(false);
        }
        let sources = self.dvr_channel_sources(&channel.id).await?;
        if sources.is_empty()
            || sources
                .iter()
                .any(|(src, max)| self.hub().has_available_provider_slot(&src.id, *max))
        {
            return Ok(false);
        }
        for (src, max) in &sources {
            if self.hub().release_idle_sessions_for_source(&src.id).await
                && self.wait_for_provider_slot(&src.id, *max).await
            {
                return Ok(false);
            }
        }

        let snap = self.hub().telemetry_snapshot().await;
        let mut capturing = Vec::new();
        for (src, _) in &sources {
            let on_source = |id: &Option<String>| id.as_deref() == Some(src.id.as_str());
            let can_preempt = self.cfg.dvr_preempt_live_viewers && src.dvr_preempt_live;
            if can_preempt
                && snap
                    .clients
                    .iter()
                    .any(|c| c.priority < 10 && on_source(&c.source_id))
            {
                return Ok(false);
            }
            for s in snap
                .channels
                .iter()
                .filter(|s| on_source(&s.active_source_id))
            {
                let (dvr, viewers): (Vec<_>, Vec<_>) = snap
                    .clients
                    .iter()
                    .filter(|c| c.channel_id == s.channel_id && c.profile_id == s.profile_id)
                    .partition(|c| c.priority >= 10);
                if dvr.is_empty() {
                    if can_preempt {
                        return Ok(false);
                    }
                } else if can_preempt || viewers.is_empty() {
                    capturing.push(s.channel_id.clone());
                }
            }
        }

        let holders: Vec<String> = ACTIVE_DVR_STATE
            .lock()
            .map(|g| {
                capturing
                    .iter()
                    .filter_map(|ch| g.capturing_channels.get(ch).cloned())
                    .collect()
            })
            .unwrap_or_default();
        let mut first_to_end: Option<LiveTvDvrRecordingRow> = None;
        for id in holders {
            if let Some(r) = self.db.get_livetv_dvr_recording(&id).await? {
                if first_to_end
                    .as_ref()
                    .is_none_or(|f| r.stop_utc < f.stop_utc)
                {
                    first_to_end = Some(r);
                }
            }
        }
        let Some(holder) = first_to_end else {
            return Ok(false);
        };
        debug!(recording_id = %rec.id, holder = %holder.id, "due recording waits for a tuner");
        if let Ok(mut g) = ACTIVE_DVR_STATE.lock() {
            g.yield_requested.insert(holder.id, Instant::now());
        }
        Ok(true)
    }
}

async fn finalize_verified_dvr_completion(
    engine: &LiveTvEngine,
    rec: &LiveTvDvrRecordingRow,
    final_path: &Path,
    temp_ts: &Path,
) {
    if verify_dvr_completion_and_ownership(engine, &rec.id, final_path)
        .await
        .unwrap_or(false)
    {
        if let Err(e) = tokio::fs::remove_file(temp_ts).await {
            warn!(recording_id = %rec.id, error = %e, "could not remove DVR capture");
        }
        if sports::is_sports_marker_recording(rec) {
            match engine.livetv_sports_link_completed_recording(&rec.id).await {
                Ok(outcome) => {
                    debug!(
                        recording_id = %rec.id,
                        ?outcome,
                        "evaluated sports replay link for verified DVR recording"
                    );
                }
                Err(e) => {
                    warn!(
                        recording_id = %rec.id,
                        error = %e,
                        "could not link verified sports DVR recording to calendar"
                    );
                }
            }
        }
    } else {
        warn!(recording_id = %rec.id, "DVR completion/ownership check failed; keeping capture");
    }
}

async fn execute_dvr_recording(
    engine: LiveTvEngine,
    rec: LiveTvDvrRecordingRow,
    temp_ts: PathBuf,
    user_stop: CancellationToken,
    app_cancel: DvrCancelTokens,
    _guard: ActiveDvrGuard,
    capture_guard: ActiveChannelCaptureGuard,
) {
    let res = run_dvr_capture_and_remux(
        &engine,
        &rec,
        &temp_ts,
        &user_stop,
        &app_cancel,
        capture_guard,
    )
    .await;

    let mut rec = rec;
    rec.temp_ts_path = Some(temp_ts.to_string_lossy().into_owned());
    rec.updated_at = Utc::now().to_rfc3339();
    let result = match res {
        Ok((path, bytes, ended_early)) => {
            rec.output_path = Some(path.to_string_lossy().into_owned());
            let kind = if rec.target_kind == "movie" {
                MediaKind::Movie
            } else {
                MediaKind::Tv
            };
            register_livetv_output(&engine, &rec.id, &rec.title, kind, &path)
                .await
                .map(|()| (path, bytes, ended_early))
        }
        Err(e) => Err(e),
    };
    match result {
        Ok((final_path, final_bytes, ended_early)) => {
            let final_str = final_path.to_string_lossy().into_owned();
            rec.status = "completed".into();
            rec.temp_ts_path = None;
            rec.bytes_written = final_bytes;
            rec.error_msg = ended_early.then(|| ENDED_EARLY_NOTE.into());
            if let Err(e) = engine.db().upsert_livetv_dvr_recording(&rec).await {
                warn!(recording_id = %rec.id, error = %e, "could not save DVR result, keeping capture");
                return;
            }
            finalize_verified_dvr_completion(&engine, &rec, &final_path, &temp_ts).await;
            if !ended_early {
                enforce_rule_keep_latest_n(&engine, &rec).await;
            }
            engine.events().publish(MonarrEvent::LiveTvDvrCompleted {
                recording_id: rec.id.clone(),
                title: rec.title.clone(),
                target_kind: rec.target_kind.clone(),
                output_path: final_str,
                at: Utc::now(),
            });
            info!(
                recording_id = %rec.id,
                title = %rec.title,
                ended_early,
                bytes = final_bytes,
                "DVR recording completed and remuxed"
            );
        }
        Err(err) => {
            warn!(
                recording_id = %rec.id,
                title = %rec.title,
                error = %err,
                "DVR recording failed"
            );
            rec.status = "failed".into();
            rec.error_msg = Some(err.to_string());
            if let Ok(meta) = tokio::fs::symlink_metadata(&temp_ts).await {
                if meta.is_file() && meta.len() > 0 {
                    rec.bytes_written = i64::try_from(meta.len()).unwrap_or(i64::MAX);
                } else {
                    let _ = tokio::fs::remove_file(&temp_ts).await;
                    rec.temp_ts_path = None;
                    rec.bytes_written = 0;
                }
            } else {
                rec.temp_ts_path = None;
            }
            if let Err(e) = engine.db().upsert_livetv_dvr_recording(&rec).await {
                warn!(recording_id = %rec.id, error = %e, "could not save failed DVR state");
            }
        }
    }
}

async fn enforce_rule_keep_latest_n(engine: &LiveTvEngine, rec: &LiveTvDvrRecordingRow) {
    let Some(ref rule_id) = rec.rule_id else {
        return;
    };
    let Ok(rules) = engine.db().list_livetv_dvr_rules().await else {
        return;
    };
    let Some(rule) = rules.into_iter().find(|r| &r.id == rule_id) else {
        return;
    };
    if rule.keep_latest_n <= 0 {
        return;
    }
    let keep = usize::try_from(rule.keep_latest_n).unwrap_or(usize::MAX);
    let Ok(all) = engine.db().list_all_livetv_dvr_recordings().await else {
        return;
    };
    let mut matching: Vec<LiveTvDvrRecordingRow> = all
        .into_iter()
        .filter(|r| {
            r.status == "completed"
                && r.rule_id.as_deref() == Some(rule_id.as_str())
                // An incomplete one must not push out a full recording.
                && r.error_msg.as_deref() != Some(ENDED_EARLY_NOTE)
        })
        .collect();
    if matching.len() <= keep {
        return;
    }
    matching.sort_by(|a, b| {
        b.start_utc
            .cmp(&a.start_utc)
            .then_with(|| b.created_at.cmp(&a.created_at))
    });
    for old in matching.into_iter().skip(keep) {
        if let Err(e) = engine.livetv_dvr_delete_recording(&old.id, true).await {
            warn!(recording_id = %old.id, rule_id = %rule_id, error = %e, "keep_latest_n prune skipped");
        }
    }
}

async fn run_dvr_capture_and_remux(
    engine: &LiveTvEngine,
    rec: &LiveTvDvrRecordingRow,
    temp_ts: &Path,
    user_stop: &CancellationToken,
    app_cancel: &DvrCancelTokens,
    capture_guard: ActiveChannelCaptureGuard,
) -> Result<(PathBuf, i64, bool)> {
    let channel = engine
        .db()
        .get_livetv_channel(&rec.channel_id)
        .await?
        .ok_or_else(|| MonarrError::NotFound("DVR channel no longer exists".into()))?;

    let profile = resolve_buffered_ts_profile(engine, &channel).await?;

    // Check upstream provider slot saturation and preempt lowest-priority live viewer if allowed,
    // unless an active matching session is already available to share.
    if !engine
        .hub()
        .has_active_session(&channel.id, &profile.id)
        .await
    {
        let sources = engine.dvr_channel_sources(&channel.id).await?;
        let slot_free = sources.iter().any(|(src, max_conns)| {
            engine
                .hub()
                .has_available_provider_slot(&src.id, *max_conns)
        });
        if !slot_free && engine.config().dvr_preempt_live_viewers {
            for (src, max_conns) in sources.iter().filter(|(src, _)| src.dvr_preempt_live) {
                let Some(kicked) = engine
                    .hub()
                    .preempt_lowest_priority_for_source(&src.id)
                    .await
                else {
                    continue;
                };
                info!(
                    recording_id = %rec.id,
                    source_id = %src.id,
                    preempted_client = %kicked,
                    "preempted non-DVR viewer for scheduled DVR recording"
                );
                tokio::select! {
                    biased;
                    _ = app_cancel.cancelled() => {
                        return Err(MonarrError::Internal(
                            "recording interrupted by shutdown".into(),
                        ));
                    }
                    _ = engine.wait_for_provider_slot(&src.id, *max_conns) => {}
                }
                break;
            }
        }
    }

    let client = ClientConnectMeta {
        token_id: None,
        client_name: format!("DVR: {}", rec.title),
        client_ip: "127.0.0.1".into(),
        protocol: "dvr".into(),
        max_concurrent_streams: 8,
        is_admin: true,
        requested_session_id: None,
        owner_key: Some(format!("dvr:{}", rec.id)),
        priority: 10,
    };

    let mut handle = tokio::select! {
        biased;
        _ = app_cancel.cancelled() => {
            return Err(MonarrError::Internal("recording interrupted by shutdown".into()));
        }
        res = engine.hub().subscribe_channel(&channel, &profile, client.clone()) => {
            match res? {
                SubscribeOutcome::Stream(h) => Some(*h),
                SubscribeOutcome::Redirect(_) => {
                    return Err(MonarrError::Policy(
                        "DVR cannot record from redirect-only stream profile".into(),
                    ));
                }
            }
        }
    };

    if let Some(parent) = temp_ts.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| MonarrError::Internal(format!("create staging dvr dir: {e}")))?;
    }
    let mut file = tokio::fs::File::create_new(temp_ts)
        .await
        .map_err(|e| MonarrError::Internal(format!("create temp DVR TS file: {e}")))?;

    let mut core_stop = rec.stop_utc;
    let mut stop_at = rec.stop_utc + rec.post_pad_mins * 60;
    let mut user_stopped = false;
    let mut ended_early_eof = false;
    let mut bytes_written: i64 = 0;
    let mut last_db_sync = Instant::now();
    let mut wall_tick = tokio::time::interval(Duration::from_secs(2));
    wall_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    'capture: loop {
        let Some(active_handle) = handle.as_mut() else {
            break 'capture;
        };
        tokio::select! {
            biased;
            _ = app_cancel.cancelled() => {
                let _ = file.flush().await;
                let _ = file.sync_all().await;
                drop(file);
                drop(handle);
                return Err(MonarrError::Internal("recording interrupted by shutdown".into()));
            }
            _ = user_stop.cancelled() => {
                user_stopped = true;
                debug!(recording_id = %rec.id, bytes_written, "DVR stopped early by user; proceeding to remux");
                break 'capture;
            }
            _ = wall_tick.tick() => {
                let now = Utc::now().timestamp();
                if now >= stop_at {
                    break 'capture;
                }
                if now >= core_stop && is_yield_requested(&rec.id) {
                    // The end may have moved since the last reload (sports overtime).
                    if let Ok(Some(fresh)) = engine.db().get_livetv_dvr_recording(&rec.id).await {
                        core_stop = fresh.stop_utc;
                        if now >= core_stop {
                            info!(recording_id = %rec.id, "ending post-padding for the next recording");
                            break 'capture;
                        }
                    }
                }
            }
            chunk_opt = active_handle.next_chunk() => {
                match chunk_opt {
                    Some(bytes) => {
                        file.write_all(&bytes)
                            .await
                            .map_err(|e| MonarrError::Internal(format!("write DVR TS: {e}")))?;
                        bytes_written = bytes_written.saturating_add(i64::try_from(bytes.len()).unwrap_or(0));
                        if last_db_sync.elapsed() >= Duration::from_secs(5) {
                            last_db_sync = Instant::now();
                            // Periodically reload stop_utc/post_pad_mins for live sports overtime extensions.
                            if let Ok(Some(fresh_rec)) = engine.db().get_livetv_dvr_recording(&rec.id).await {
                                let fresh_stop = fresh_rec.stop_utc + fresh_rec.post_pad_mins * 60;
                                if fresh_stop > stop_at {
                                    stop_at = fresh_stop;
                                }
                            }
                            let _ = engine
                                .db()
                                .update_livetv_dvr_recording_progress(
                                    &rec.id,
                                    "recording",
                                    None,
                                    None,
                                    bytes_written,
                                    None,
                                )
                                .await;
                        }
                    }
                    None => {
                        // Drop the dead stream handle first so client_count & upstream slot release promptly.
                        handle = None;
                        let now_ts = Utc::now().timestamp();
                        if now_ts >= stop_at {
                            break 'capture;
                        }
                        let remaining_secs = u64::try_from((stop_at - now_ts).max(0)).unwrap_or(0);
                        let grace = DVR_RESUBSCRIBE_GRACE_WINDOW.min(Duration::from_secs(remaining_secs));
                        let deadline = tokio::time::Instant::now() + grace;
                        let mut attempt = 0u32;
                        let mut recovered_chunk: Option<bytes::Bytes> = None;

                        while tokio::time::Instant::now() < deadline {
                            let backoff_ms = 150u64.saturating_mul(1u64 << attempt.min(4)).min(1_500);
                            attempt = attempt.saturating_add(1);
                            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                            let wait = Duration::from_millis(backoff_ms).min(rem);
                            if !wait.is_zero() {
                                tokio::select! {
                                    biased;
                                    _ = app_cancel.cancelled() => {
                                        let _ = file.flush().await;
                                        let _ = file.sync_all().await;
                                        drop(file);
                                        return Err(MonarrError::Internal("recording interrupted by shutdown".into()));
                                    }
                                    _ = user_stop.cancelled() => {
                                        user_stopped = true;
                                        break 'capture;
                                    }
                                    _ = tokio::time::sleep(wait) => {}
                                }
                            }
                            if Utc::now().timestamp() >= stop_at {
                                break 'capture;
                            }
                            if !engine.hub().has_active_session(&channel.id, &profile.id).await
                                && engine.config().dvr_preempt_live_viewers
                            {
                                if let Ok(sources) = engine.dvr_channel_sources(&channel.id).await {
                                    let slot_free = sources.iter().any(|(src, max_conns)| {
                                        engine.hub().has_available_provider_slot(&src.id, *max_conns)
                                    });
                                    if !slot_free {
                                        for (src, max_conns) in sources.iter().filter(|(s, _)| s.dvr_preempt_live) {
                                            if engine.hub().preempt_lowest_priority_for_source(&src.id).await.is_some() {
                                                let _ = tokio::time::timeout(
                                                    Duration::from_millis(500),
                                                    engine.wait_for_provider_slot(&src.id, *max_conns),
                                                ).await;
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                            let sub_rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                            if sub_rem.is_zero() {
                                break;
                            }
                            let sub_res = tokio::select! {
                                biased;
                                _ = app_cancel.cancelled() => {
                                    let _ = file.flush().await;
                                    let _ = file.sync_all().await;
                                    drop(file);
                                    return Err(MonarrError::Internal("recording interrupted by shutdown".into()));
                                }
                                _ = user_stop.cancelled() => {
                                    user_stopped = true;
                                    break 'capture;
                                }
                                r = tokio::time::timeout(sub_rem, engine.hub().subscribe_channel(&channel, &profile, client.clone())) => r,
                            };
                            let Ok(Ok(SubscribeOutcome::Stream(mut new_h))) = sub_res else {
                                continue;
                            };
                            let chunk_rem = deadline.saturating_duration_since(tokio::time::Instant::now());
                            if chunk_rem.is_zero() {
                                break;
                            }
                            let first_chunk = tokio::select! {
                                biased;
                                _ = app_cancel.cancelled() => {
                                    let _ = file.flush().await;
                                    let _ = file.sync_all().await;
                                    drop(file);
                                    return Err(MonarrError::Internal("recording interrupted by shutdown".into()));
                                }
                                _ = user_stop.cancelled() => {
                                    user_stopped = true;
                                    break 'capture;
                                }
                                r = tokio::time::timeout(chunk_rem, new_h.next_chunk()) => r,
                            };
                            if let Ok(Some(first_bytes)) = first_chunk {
                                info!(
                                    recording_id = %rec.id,
                                    attempt,
                                    "DVR recording re-subscribed and resumed after transient hub disconnect"
                                );
                                handle = Some(*new_h);
                                recovered_chunk = Some(first_bytes);
                                break;
                            }
                        }

                        if let Some(first_bytes) = recovered_chunk {
                            file.write_all(&first_bytes)
                                .await
                                .map_err(|e| MonarrError::Internal(format!("write DVR TS: {e}")))?;
                            bytes_written = bytes_written
                                .saturating_add(i64::try_from(first_bytes.len()).unwrap_or(0));
                        } else {
                            if Utc::now().timestamp() + 10 < stop_at {
                                ended_early_eof = true;
                            }
                            break 'capture;
                        }
                    }
                }
            }
        }
        if Utc::now().timestamp() >= stop_at {
            break 'capture;
        }
    }

    file.flush()
        .await
        .map_err(|e| MonarrError::Internal(format!("flush DVR TS: {e}")))?;
    file.sync_all()
        .await
        .map_err(|e| MonarrError::Internal(format!("sync DVR TS: {e}")))?;
    drop(file);
    drop(handle);
    drop(capture_guard);
    engine.dvr_tasks().capture_ended.notify_one();

    if bytes_written <= 0 {
        return Err(MonarrError::Network(
            "no MPEG-TS bytes captured before recording ended".into(),
        ));
    }

    let (path, bytes) = remux_and_publish_dvr(
        engine,
        rec,
        &channel.name,
        temp_ts,
        bytes_written,
        app_cancel,
    )
    .await?;
    Ok((path, bytes, ended_early_eof && !user_stopped))
}

// Keep all program packets and timing intact when the requested output is TS.
async fn write_dvr_ts(input: &Path, output: tokio::fs::File) -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader, BufWriter};
    let path = input.to_owned();
    let file = tokio::task::spawn_blocking(move || monarr_probe::regular_file_nofollow(&path))
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))??
        .ok_or_else(|| MonarrError::Storage("invalid DVR capture".into()))?;
    let mut reader = BufReader::with_capacity(188 * 1024, tokio::fs::File::from_std(file));
    let mut writer = BufWriter::with_capacity(188 * 1024, output);
    let mut packet = [0u8; 188];
    let (mut pat, mut pes) = (false, false);
    while reader.read(&mut packet[..1]).await? != 0 {
        reader.read_exact(&mut packet[1..]).await?;
        let pid = u16::from_be_bytes([packet[1] & 31, packet[2]]);
        let mode = (packet[3] >> 4) & 3;
        let start = if mode & 2 != 0 {
            5 + usize::from(packet[4])
        } else {
            4
        };
        if packet[0] != 0x47
            || mode == 0
            || start > 188
            || (mode == 3 && start == 188)
            || (mode == 2 && start != 188)
        {
            return Err(MonarrError::Parse("Invalid DVR transport packet".into()));
        }
        if pid == 8191 {
            continue;
        }
        if packet[1] & 0xc0 == 0x40 && mode & 1 != 0 {
            let data = &packet[start..];
            if pid == 0 {
                pat |= data.get(1 + usize::from(data[0])) == Some(&0);
            } else {
                pes |= data.starts_with(&[0, 0, 1]);
            }
        }
        writer.write_all(&packet).await?;
    }
    if !pat || !pes {
        return Err(MonarrError::Parse(
            "DVR recording lacks a program table or media packets".into(),
        ));
    }
    writer.flush().await?;
    writer.get_ref().sync_all().await?;
    Ok(())
}

/// The blocking worker owns its scratch name for the full attempt. Dropping
/// the awaiting future cancels the scan and cleans its files even on shutdown.
async fn native_dvr_stage(
    input: &Path,
    target: &Path,
    mkv: bool,
    app_cancel: &DvrCancelTokens,
) -> Result<Option<StagedFileCleanupGuard>> {
    let input = input.to_owned();
    let output = target.to_owned();
    let cancel = app_cancel.app.child_token();
    let _guard = cancel.clone().drop_guard();
    let lifecycle = app_cancel.lifecycle.clone();
    let task = tokio::task::spawn_blocking(move || -> Result<Option<StagedFileCleanupGuard>> {
        let stopped = || cancel.is_cancelled() || lifecycle.is_cancelled();
        let source = monarr_probe::regular_file_nofollow(&input)?
            .ok_or_else(|| MonarrError::Storage("invalid DVR capture".into()))?;
        let file = std::fs::OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&output)?;
        let scratch = StagedFileCleanupGuard(Some(output));
        if let Err(e) = crate::transport::remux(source, file, mkv, stopped) {
            if e.is::<std::io::Error>()
                && !e
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|e| e.kind() == std::io::ErrorKind::UnexpectedEof)
            {
                return Err(MonarrError::Storage("DVR packet-copy I/O failure".into()));
            }
            debug!(reason=%e,"DVR transport requires compatibility muxer");
            return Ok(None);
        }
        Ok(Some(scratch))
    });
    let result = tokio::time::timeout(Duration::from_secs(1800), task)
        .await
        .map_err(|_| MonarrError::Internal("DVR packet copy timed out".into()))?
        .map_err(|e| MonarrError::Internal(format!("DVR packet copy failed: {e}")))??;
    if app_cancel.app.is_cancelled() || app_cancel.lifecycle.is_cancelled() {
        return Err(MonarrError::Internal("DVR interrupted by shutdown".into()));
    }
    Ok(result)
}

async fn remux_and_publish_dvr(
    engine: &LiveTvEngine,
    rec: &LiveTvDvrRecordingRow,
    channel_name: &str,
    temp_ts: &Path,
    bytes_written: i64,
    app_cancel: &DvrCancelTokens,
) -> Result<(PathBuf, i64)> {
    // Remux `.ts` -> `.mkv` or `.mp4` in staging, then place cleanly in library folder.
    let remux_ext = if engine.config().dvr_remux_format.eq_ignore_ascii_case("ts") {
        "ts"
    } else if engine.config().dvr_remux_format.eq_ignore_ascii_case("mp4") {
        "mp4"
    } else {
        "mkv"
    };
    let staged_out = staging_dvr_dir(engine).join(format!(
        "{}-{}.{remux_ext}",
        rec.id,
        Uuid::new_v4().simple()
    ));
    let _ = engine
        .db()
        .update_livetv_dvr_recording_progress(&rec.id, "remuxing", None, None, bytes_written, None)
        .await;

    let mut staged_guard = StagedFileCleanupGuard(None);
    if remux_ext == "ts" {
        let out = tokio::fs::File::create_new(&staged_out).await?;
        staged_guard.0 = Some(staged_out.clone());
        tokio::select! {
            _=app_cancel.cancelled()=>return Err(MonarrError::Internal("DVR interrupted by shutdown".into())),
            result=write_dvr_ts(temp_ts,out)=>result?,
        }
    } else {
        let _permit = tokio::select! {
            biased;
            _ = app_cancel.cancelled() => {
                return Err(MonarrError::Internal("remux interrupted by shutdown".into()));
            }
            res = engine.admission().acquire_ffmpeg() => res?,
        };
        if let Some(guard) =
            native_dvr_stage(temp_ts, &staged_out, remux_ext == "mkv", app_cancel).await?
        {
            staged_guard = guard;
            debug!(format = remux_ext, "DVR recording remuxed with Rust");
        } else {
            let mut args = build_dvr_remux_args(temp_ts, &staged_out);
            // Each attempt owns a new name, including after an interrupted remux.
            args.retain(|arg| arg != "-y");
            args.insert(0, "-n".into());
            debug!(
                bin = %engine.config().ffmpeg_bin,
                argv = ?redact_ffmpeg_argv(&args),
                "remuxing DVR TS recording"
            );
            staged_guard.0 = Some(staged_out.clone());
            let mut cmd = sanitized_ffmpeg_command(&engine.config().ffmpeg_bin);
            cmd.args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .kill_on_drop(true);

            let mut child = cmd.spawn().map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    MonarrError::Config(format!(
                        "ffmpeg binary '{}' not found for DVR remux",
                        engine.config().ffmpeg_bin
                    ))
                } else {
                    MonarrError::Internal(format!("DVR remux spawn error: {e}"))
                }
            })?;
            let mut stderr_pipe = child.stderr.take();
            let stderr_tail = std::sync::Arc::new(Mutex::new(Vec::<u8>::with_capacity(4096)));
            let tail_clone = std::sync::Arc::clone(&stderr_tail);
            let err_task = tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                if let Some(ref mut err) = stderr_pipe {
                    let mut buf = [0u8; 1024];
                    while let Ok(n) = err.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        if let Ok(mut g) = tail_clone.lock() {
                            if g.len() + n > 4096 {
                                let drop_n = (g.len() + n - 4096).min(g.len());
                                g.drain(0..drop_n);
                            }
                            g.extend_from_slice(&buf[..n]);
                        }
                    }
                }
            });

            let status = tokio::select! {
                biased;
                _ = app_cancel.cancelled() => {
                    let _ = child.kill().await;
                    let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
                    err_task.abort();
                    let _ = tokio::fs::remove_file(&staged_out).await;
                    return Err(MonarrError::Internal("remux interrupted by shutdown".into()));
                }
                res = tokio::time::timeout(Duration::from_secs(1800), child.wait()) => {
                    match res {
                        Ok(Ok(st)) => st,
                        Ok(Err(e)) => {
                            err_task.abort();
                            let _ = tokio::fs::remove_file(&staged_out).await;
                            return Err(MonarrError::Internal(format!("DVR remux wait error: {e}")));
                        }
                        Err(_) => {
                            let _ = child.kill().await;
                            let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
                            err_task.abort();
                            let _ = tokio::fs::remove_file(&staged_out).await;
                            return Err(MonarrError::Internal("ffmpeg DVR remux timed out".into()));
                        }
                    }
                }
            };
            let _ = tokio::time::timeout(Duration::from_millis(200), err_task).await;

            if !status.success() {
                let _ = tokio::fs::remove_file(&staged_out).await;
                let raw_err = stderr_tail
                    .lock()
                    .map(|g| String::from_utf8_lossy(&g).into_owned())
                    .unwrap_or_default();
                let snippet: String = monarr_core::redact_url_secrets(&raw_err)
                    .chars()
                    .take(240)
                    .collect();
                return Err(MonarrError::Internal(format!(
                    "ffmpeg DVR remux failed ({status}): {snippet}"
                )));
            }
        }
    }
    let meta = tokio::fs::symlink_metadata(&staged_out)
        .await
        .map_err(|e| MonarrError::Storage(format!("inspect remux output: {e}")))?;
    if !meta.is_file() || meta.len() == 0 {
        let _ = tokio::fs::remove_file(&staged_out).await;
        return Err(MonarrError::Storage("No DVR media produced".into()));
    }
    let final_bytes = i64::try_from(meta.len()).unwrap_or(i64::MAX);

    let base_root = engine.config().dvr_output_dir.clone().unwrap_or_else(|| {
        if rec.target_kind.eq_ignore_ascii_case("movie") {
            engine.movie_root().join("DVR")
        } else {
            engine.tv_root().join("DVR")
        }
    });
    let channel_dir = sanitize_media_component(channel_name, "LiveTV");
    let dest_dir = base_root.join(channel_dir);
    let ts_dt = DateTime::<Utc>::from_timestamp(rec.start_utc, 0).unwrap_or_else(Utc::now);
    let stem = format!(
        "{} - {}",
        sanitize_media_component(&rec.title, "Recording"),
        ts_dt.format("%Y-%m-%d %H%M")
    );
    let final_path = ensure_unique_dest_path(&dest_dir, &stem, remux_ext, &rec.id);

    let roots = allowed_livetv_media_roots(engine);
    if app_cancel.app.is_cancelled() || app_cancel.lifecycle.is_cancelled() {
        return Err(MonarrError::Internal(
            "DVR interrupted before publication".into(),
        ));
    }
    move_file_into_place_under_roots(&staged_out, &final_path, &roots)
        .await
        .map_err(|e| {
            let _ = std::fs::remove_file(&staged_out);
            MonarrError::Storage(format!(
                "DVR publication failed, staged output '{}' cleaned up: {e}",
                staged_out.display()
            ))
        })?;
    staged_guard.disarm();

    Ok((final_path, final_bytes))
}

pub(crate) fn sanitized_ffmpeg_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(program);
    cmd.env_clear();
    cmd.env("LC_ALL", "C");
    for key in [
        "PATH",
        "HOME",
        "TMPDIR",
        "LANG",
        "TZ",
        "LD_LIBRARY_PATH",
        "DYLD_LIBRARY_PATH",
        "DYLD_FALLBACK_LIBRARY_PATH",
        "LIBVA_DRIVER_NAME",
        "LIBVA_DRIVERS_PATH",
    ] {
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
    cmd
}

struct StagedFileCleanupGuard(Option<PathBuf>);

impl StagedFileCleanupGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for StagedFileCleanupGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use monarr_core::{EventBus, LiveTvModuleConfig, SecretVault};
    use monarr_db::Database;
    use monarr_kernel::{
        ContainerMemoryBudget, HttpClientPool, MemoryPressureMonitor, SharedAdmissionController,
        MIB,
    };
    use std::sync::Arc;
    use tempfile::tempdir;

    pub(crate) fn test_engine(cfg: LiveTvModuleConfig, dir: &Path) -> LiveTvEngine {
        let db = Database::open(&dir.join("monarr.db")).unwrap();
        let vault = SecretVault::from_raw_key([0x42; 32]);
        let http = HttpClientPool::new().unwrap();
        let budget = ContainerMemoryBudget::from_cgroup_limit(Some(256 * MIB));
        let admission = SharedAdmissionController::new(&budget);
        let memory = Arc::new(MemoryPressureMonitor::new(budget));
        let events = EventBus::default();
        LiveTvEngine::new(
            cfg,
            dir.to_path_buf(),
            db,
            vault,
            http,
            admission,
            memory,
            events,
        )
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn native_transport_playout_to_recovered_recording() {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../monarr-probe/tests/fixtures/gray-silence.mp4");
        for format in ["mp4", "mkv"] {
            let dir = tempdir().unwrap();
            let staging = dir.path().join("staging");
            let engine = test_engine(
                LiveTvModuleConfig {
                    ffmpeg_bin: dir
                        .path()
                        .join("no-external-muxer")
                        .to_string_lossy()
                        .into_owned(),
                    dvr_remux_format: format.to_owned(),
                    allowed_local_roots: vec![dir.path().to_owned()],
                    ..Default::default()
                },
                dir.path(),
            )
            .with_media_roots(
                dir.path().join("movies"),
                dir.path().join("tv"),
                staging.clone(),
            );
            let now = Utc::now().to_rfc3339();
            engine
                .db()
                .upsert_livetv_channel(&LiveTvChannelRow {
                    id: "native-tv".into(),
                    xc_stream_id: None,
                    channel_number: Some(10.0),
                    name: "Recovery TV".into(),
                    slug: "native-tv".into(),
                    group_id: None,
                    logo_url_hint: None,
                    logo_cache_key: None,
                    epg_channel_id: None,
                    epg_match_mode: "none".into(),
                    dummy_epg_block_mins: 60,
                    timeshift_mins: 0,
                    stream_profile_id: Some("direct".into()),
                    is_hd: true,
                    is_favorite: false,
                    catchup_mode: None,
                    catchup_days: 0,
                    catchup_source_template: None,
                    enabled: true,
                    created_at: now.clone(),
                    updated_at: now.clone(),
                })
                .await
                .unwrap();

            use crate::playout::*;
            let path = dir.path().join("fixture.mp4");
            std::fs::copy(&fixture, &path).unwrap();
            let source = decode_tests::register_fixture(
                engine.db(),
                dir.path(),
                "fixture",
                "Local video",
                path,
            )
            .await;
            let anchor = Utc::now().timestamp();
            engine
                .publish_playout_revision(PlayoutPublishRequest {
                    channel_id: "native-tv".into(),
                    source_id: "virtual".into(),
                    expected_revision: Some(0),
                    anchor_utc: anchor,
                    published_at_utc: anchor,
                    timezone: PlayoutTimezone::utc(),
                    order: PlayoutSlotOrder::Ordered,
                    items: vec![PlayoutSourceItem {
                        media_file_id: source.id,
                        duration_secs: 1,
                        is_filler: false,
                    }],
                    approved_filler_ids: Vec::new(),
                    loop_schedule: true,
                })
                .await
                .unwrap();
            let channel = engine
                .db()
                .get_livetv_channel("native-tv")
                .await
                .unwrap()
                .unwrap();
            let response = try_open_playout_stream_response(
                &engine,
                &channel,
                PlayoutStreamOutput::MpegTs,
                false,
            )
            .await
            .unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::OK);
            let body = response.into_body();
            let body = axum::body::to_bytes(body, 2 * 1024 * 1024).await.unwrap();
            assert!(!body.is_empty());
            assert_eq!(body.len() % 188, 0);
            assert!(body
                .as_chunks::<188>()
                .0
                .iter()
                .all(|packet| packet[0] == 0x47));
            if format == "mp4" {
                for mode_transcode in [false, true] {
                    let response = try_open_playout_stream_response(
                        &engine,
                        &channel,
                        PlayoutStreamOutput::WebFmp4 {
                            mode_transcode,
                            hw_accel: monarr_core::config::HwAccelMode::None,
                        },
                        false,
                    )
                    .await
                    .unwrap();
                    assert_eq!(response.status(), axum::http::StatusCode::OK);
                    assert_eq!(
                        response.headers()[axum::http::header::CONTENT_TYPE],
                        "video/mp4"
                    );
                    let movie = axum::body::to_bytes(response.into_body(), 2 * 1024 * 1024)
                        .await
                        .unwrap();
                    assert_eq!(&movie[4..8], b"ftyp");
                    for tag in [b"moov", b"avcC", b"esds", b"moof", b"mdat"] {
                        assert!(movie.windows(4).any(|w| w == tag));
                    }
                }
            }
            let ts_dir = staging.join("dvr");
            std::fs::create_dir_all(&ts_dir).unwrap();
            let ts_path = ts_dir.join("native-dvr-e2e.ts");
            std::fs::write(&ts_path, &body).unwrap();
            let rec = LiveTvDvrRecordingRow {
                id: "native-dvr-e2e".into(),
                channel_id: "native-tv".into(),
                channel_name: "Recovery TV".into(),
                epg_programme_id: None,
                rule_id: None,
                title: "Morning Show".into(),
                subtitle: None,
                category: None,
                kind: "manual".into(),
                target_kind: "tv".into(),
                start_utc: 1_700_000_000,
                stop_utc: 1_700_003_600,
                pre_pad_mins: 0,
                post_pad_mins: 0,
                status: "remuxing".into(),
                temp_ts_path: Some(ts_path.to_string_lossy().into_owned()),
                output_path: None,
                bytes_written: body.len() as i64,
                error_msg: None,
                created_at: now.clone(),
                updated_at: now.clone(),
            };
            engine.db().upsert_livetv_dvr_recording(&rec).await.unwrap();
            recover_interrupted_dvr_and_vod(&engine).await;

            let after_crash = engine
                .db()
                .get_livetv_dvr_recording("native-dvr-e2e")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(after_crash.status, "failed");
            assert!(ts_path.exists());

            let recovered = engine
                .livetv_dvr_recover_recording("native-dvr-e2e")
                .await
                .unwrap();
            assert_eq!(recovered["status"], "completed");
            let out_path = PathBuf::from(recovered["output_path"].as_str().unwrap());
            assert_eq!(out_path.extension().unwrap(), format);
            let inspection = monarr_probe::ffprobe(
                Path::new("no-external-probe"),
                &out_path,
                monarr_probe::Profile::Integrity,
            )
            .await
            .unwrap();
            let report: serde_json::Value = serde_json::from_slice(&inspection.stdout).unwrap();
            let streams = report["streams"].as_array().unwrap();
            assert!(streams.iter().any(|s| s["codec_name"] == "h264"));
            assert!(streams.iter().any(|s| s["codec_name"] == "aac"));
            assert!(!ts_path.exists());
            assert_eq!(engine.db().list_media_files(None).await.unwrap().len(), 2);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dvr_interrupted_remux_recovers_once_and_preserves_conflicting_owner() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let remux_tool = dir.path().join("remux.sh");
        std::fs::write(
            &remux_tool,
            "#!/bin/sh\nin=\"\"\nout=\"\"\nprev=\"\"\nfor a in \"$@\"; do\n  if [ \"$prev\" = \"-i\" ]; then in=\"$a\"; fi\n  prev=\"$a\"\n  out=\"$a\"\ndone\ncp \"$in\" \"$out\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&remux_tool, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cfg = LiveTvModuleConfig {
            ffmpeg_bin: remux_tool.to_string_lossy().to_string(),
            ..Default::default()
        };
        let tv_root = dir.path().join("tv");
        let movie_root = dir.path().join("movies");
        let staging = dir.path().join("staging");
        let engine = test_engine(cfg, dir.path()).with_media_roots(
            movie_root,
            tv_root.clone(),
            staging.clone(),
        );

        let now = Utc::now().to_rfc3339();
        engine
            .db()
            .upsert_livetv_channel(&LiveTvChannelRow {
                id: "ch-rec".into(),
                xc_stream_id: None,
                channel_number: Some(10.0),
                name: "Recovery TV".into(),
                slug: "ch-rec".into(),
                group_id: None,
                logo_url_hint: None,
                logo_cache_key: None,
                epg_channel_id: None,
                epg_match_mode: "none".into(),
                dummy_epg_block_mins: 60,
                timeshift_mins: 0,
                stream_profile_id: Some("direct".into()),
                is_hd: true,
                is_favorite: false,
                catchup_mode: None,
                catchup_days: 0,
                catchup_source_template: None,
                enabled: true,
                created_at: now.clone(),
                updated_at: now.clone(),
            })
            .await
            .unwrap();

        // 1. Interrupted remux with retained TS capture recovers into one playable registration.
        let ts_dir = staging.join("dvr");
        std::fs::create_dir_all(&ts_dir).unwrap();
        let ts_path = ts_dir.join("dvr-rec1.ts");
        std::fs::write(&ts_path, b"TS_CAPTURE_BYTES_1234").unwrap();
        let rec = LiveTvDvrRecordingRow {
            id: "dvr-rec1".into(),
            channel_id: "ch-rec".into(),
            channel_name: "Recovery TV".into(),
            epg_programme_id: None,
            rule_id: None,
            title: "Morning Show".into(),
            subtitle: None,
            category: None,
            kind: "manual".into(),
            target_kind: "tv".into(),
            start_utc: 1_700_000_000,
            stop_utc: 1_700_003_600,
            pre_pad_mins: 0,
            post_pad_mins: 0,
            status: "remuxing".into(),
            temp_ts_path: Some(ts_path.to_string_lossy().into_owned()),
            output_path: None,
            bytes_written: 21,
            error_msg: None,
            created_at: now.clone(),
            updated_at: now.clone(),
        };
        engine.db().upsert_livetv_dvr_recording(&rec).await.unwrap();
        recover_interrupted_dvr_and_vod(&engine).await;

        let after_crash = engine
            .db()
            .get_livetv_dvr_recording("dvr-rec1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(after_crash.status, "failed");
        assert!(ts_path.exists());

        let recovered = engine
            .livetv_dvr_recover_recording("dvr-rec1")
            .await
            .unwrap();
        assert_eq!(recovered["status"], "completed");
        let out_path = PathBuf::from(recovered["output_path"].as_str().unwrap());
        assert_eq!(std::fs::read(&out_path).unwrap(), b"TS_CAPTURE_BYTES_1234");
        assert!(!ts_path.exists());
        assert_eq!(engine.db().list_media_files(None).await.unwrap().len(), 1);

        // 2. Conflicting owner keeps its file and registration; failed capture stays intact.
        let conflict_ts = ts_dir.join("dvr-rec2.ts");
        std::fs::write(&conflict_ts, b"OTHER_CAPTURE_9999").unwrap();
        let conflict_rec = LiveTvDvrRecordingRow {
            id: "dvr-rec2".into(),
            channel_id: "ch-rec".into(),
            channel_name: "Recovery TV".into(),
            epg_programme_id: None,
            rule_id: None,
            title: "Morning Show".into(),
            subtitle: None,
            category: None,
            kind: "manual".into(),
            target_kind: "tv".into(),
            start_utc: 1_700_000_000,
            stop_utc: 1_700_003_600,
            pre_pad_mins: 0,
            post_pad_mins: 0,
            status: "failed".into(),
            temp_ts_path: Some(conflict_ts.to_string_lossy().into_owned()),
            output_path: Some(out_path.to_string_lossy().into_owned()),
            bytes_written: 18,
            error_msg: Some("registration failed".into()),
            created_at: now.clone(),
            updated_at: now,
        };
        engine
            .db()
            .upsert_livetv_dvr_recording(&conflict_rec)
            .await
            .unwrap();

        assert!(engine
            .livetv_dvr_recover_recording("dvr-rec2")
            .await
            .is_err());
        assert_eq!(std::fs::read(&out_path).unwrap(), b"TS_CAPTURE_BYTES_1234");
        assert_eq!(std::fs::read(&conflict_ts).unwrap(), b"OTHER_CAPTURE_9999");
        let still_failed = engine
            .db()
            .get_livetv_dvr_recording("dvr-rec2")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(still_failed.status, "failed");
        assert_eq!(engine.db().list_media_files(None).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn dvr_schedule_and_rules_preserve_idempotent_identity_on_reschedule_and_colliding_channels(
    ) {
        use monarr_db::livetv::{LiveTvEpgChannelRow, LiveTvEpgProgrammeRow, LiveTvEpgSourceRow};

        let dir = tempdir().unwrap();
        let engine = test_engine(LiveTvModuleConfig::default(), dir.path());
        let now_dt = Utc::now();
        let now_str = now_dt.to_rfc3339();
        let now = now_dt.timestamp();

        engine
            .db()
            .upsert_livetv_epg_source(&LiveTvEpgSourceRow {
                id: "epgsrc-p15d".into(),
                name: "P15D EPG".into(),
                kind: "xmltv_file".into(),
                source_id: None,
                vault_secret_key: None,
                url_hint: None,
                priority: 1,
                refresh_interval_secs: 3600,
                retention_past_hours: 24,
                retention_future_hours: 48,
                ingest_matched_only: false,
                allow_private_ip: false,
                enabled: true,
                etag: None,
                last_modified: None,
                last_sync_at: None,
                last_channel_count: 2,
                last_programme_count: 2,
                last_error: None,
                created_at: now_str.clone(),
                updated_at: now_str.clone(),
            })
            .await
            .unwrap();

        engine
            .db()
            .upsert_livetv_epg_channels_batch(&[
                LiveTvEpgChannelRow {
                    id: "epg-p15d-1".into(),
                    epg_source_id: "epgsrc-p15d".into(),
                    xmltv_id: "p15d.1".into(),
                    display_name: "News One".into(),
                    normalized_name: "newsone".into(),
                    icon_url_hint: None,
                },
                LiveTvEpgChannelRow {
                    id: "epg-p15d-2".into(),
                    epg_source_id: "epgsrc-p15d".into(),
                    xmltv_id: "p15d.2".into(),
                    display_name: "News Two".into(),
                    normalized_name: "newstwo".into(),
                    icon_url_hint: None,
                },
            ])
            .await
            .unwrap();

        for (cid, name, epg_id) in [
            ("ch-p15d-sched-1", "News One", "epg-p15d-1"),
            ("ch-p15d-sched-2", "News Two", "epg-p15d-2"),
        ] {
            engine
                .db()
                .upsert_livetv_channel(&LiveTvChannelRow {
                    id: cid.into(),
                    xc_stream_id: None,
                    channel_number: Some(1.0),
                    name: name.into(),
                    slug: cid.into(),
                    group_id: None,
                    logo_url_hint: None,
                    logo_cache_key: None,
                    epg_channel_id: Some(epg_id.into()),
                    epg_match_mode: "manual".into(),
                    dummy_epg_block_mins: 60,
                    timeshift_mins: 0,
                    stream_profile_id: Some("direct".into()),
                    is_hd: true,
                    is_favorite: false,
                    catchup_mode: None,
                    catchup_days: 0,
                    catchup_source_template: None,
                    enabled: true,
                    created_at: now_str.clone(),
                    updated_at: now_str.clone(),
                })
                .await
                .unwrap();
        }

        let start = now + 1800;
        let stop = start + 3600;
        engine
            .db()
            .upsert_livetv_epg_programmes_chunked(&[
                LiveTvEpgProgrammeRow {
                    id: 0,
                    epg_channel_id: "epg-p15d-1".into(),
                    start_utc: start,
                    stop_utc: stop,
                    title: "Evening News".into(),
                    subtitle: None,
                    description: None,
                    category: None,
                    icon_url_hint: None,
                    season_num: None,
                    episode_num: None,
                    catchup_id: None,
                    flags: 0,
                },
                LiveTvEpgProgrammeRow {
                    id: 0,
                    epg_channel_id: "epg-p15d-2".into(),
                    start_utc: start,
                    stop_utc: stop,
                    title: "Evening News".into(),
                    subtitle: None,
                    description: None,
                    category: None,
                    icon_url_hint: None,
                    season_num: None,
                    episode_num: None,
                    catchup_id: None,
                    flags: 0,
                },
            ])
            .await
            .unwrap();

        engine
            .db()
            .upsert_livetv_dvr_rule(&LiveTvDvrRuleRow {
                id: "rule-p15d-news".into(),
                name: "Evening News".into(),
                enabled: true,
                channel_id: None,
                title_regex: "Evening News".into(),
                category_filter: None,
                pre_pad_mins: 0,
                post_pad_mins: 0,
                target_kind: "tv".into(),
                keep_latest_n: 0,
                created_at: now_str.clone(),
                updated_at: now_str.clone(),
            })
            .await
            .unwrap();

        // Separate programs on different channels with colliding times both schedule cleanly.
        engine.evaluate_dvr_rules().await;
        let first_pass = engine.db().list_livetv_dvr_recordings(None).await.unwrap();
        assert_eq!(first_pass.len(), 2);
        let ch1_rec = first_pass
            .iter()
            .find(|r| r.channel_id == "ch-p15d-sched-1")
            .unwrap()
            .clone();
        let ch2_rec = first_pass
            .iter()
            .find(|r| r.channel_id == "ch-p15d-sched-2")
            .unwrap()
            .clone();
        assert_ne!(ch1_rec.id, ch2_rec.id);

        // Idempotent manual/EPG schedule call returns the existing job identity.
        let ch2_prog_id = ch2_rec.epg_programme_id.unwrap();
        let dup_sched = engine
            .livetv_dvr_schedule_recording(json!({ "programme_id": ch2_prog_id }))
            .await
            .unwrap();
        assert_eq!(dup_sched["id"], ch2_rec.id);

        // Guide revision shifts ch-1 start_utc while still scheduled: keeps idempotent job id.
        let shifted_start = start + 300;
        let shifted_stop = stop + 300;
        engine
            .db()
            .upsert_livetv_epg_programmes_chunked(&[LiveTvEpgProgrammeRow {
                id: 0,
                epg_channel_id: "epg-p15d-1".into(),
                start_utc: shifted_start,
                stop_utc: shifted_stop,
                title: "Evening News".into(),
                subtitle: None,
                description: None,
                category: None,
                icon_url_hint: None,
                season_num: None,
                episode_num: None,
                catchup_id: None,
                flags: 0,
            }])
            .await
            .unwrap();
        engine.evaluate_dvr_rules().await;

        let after_resched = engine.db().list_livetv_dvr_recordings(None).await.unwrap();
        assert_eq!(after_resched.len(), 2);
        let ch1_updated = engine
            .db()
            .get_livetv_dvr_recording(&ch1_rec.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ch1_updated.start_utc, shifted_start);
        assert_eq!(ch1_updated.stop_utc, shifted_stop);

        // While tuner is reserved ("recording"), another guide revision / schedule attempt must not
        // double-allocate or create a duplicate job.
        engine
            .db()
            .update_livetv_dvr_recording_progress(&ch1_rec.id, "recording", None, None, 1024, None)
            .await
            .unwrap();
        let (_job_guard, _cap_guard) = {
            let mut g = ACTIVE_DVR_STATE.lock().unwrap();
            g.jobs.insert(ch1_rec.id.clone(), CancellationToken::new());
            g.capturing_channels
                .insert("ch-p15d-sched-1".into(), ch1_rec.id.clone());
            (
                ActiveDvrGuard(ch1_rec.id.clone()),
                ActiveChannelCaptureGuard {
                    channel_id: "ch-p15d-sched-1".into(),
                    rec_id: ch1_rec.id.clone(),
                },
            )
        };
        engine
            .db()
            .upsert_livetv_epg_programmes_chunked(&[LiveTvEpgProgrammeRow {
                id: 0,
                epg_channel_id: "epg-p15d-1".into(),
                start_utc: shifted_start + 300,
                stop_utc: shifted_stop + 300,
                title: "Evening News".into(),
                subtitle: None,
                description: None,
                category: None,
                icon_url_hint: None,
                season_num: None,
                episode_num: None,
                catchup_id: None,
                flags: 0,
            }])
            .await
            .unwrap();
        engine.evaluate_dvr_rules().await;
        let overlap_manual = engine
            .livetv_dvr_schedule_recording(json!({
                "channel_id": "ch-p15d-sched-1",
                "title": "Evening News",
                "start_utc": shifted_start + 300,
                "stop_utc": shifted_stop + 300
            }))
            .await
            .unwrap();
        assert_eq!(overlap_manual["id"], ch1_rec.id);
        assert_eq!(overlap_manual["status"], "recording");
        assert_eq!(
            engine
                .db()
                .list_livetv_dvr_recordings(None)
                .await
                .unwrap()
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn dvr_launch_prevents_double_tuner_allocation_and_cancellation_race_preserves_recording()
    {
        let dir = tempdir().unwrap();
        let engine = test_engine(LiveTvModuleConfig::default(), dir.path());
        let now_dt = Utc::now();
        let now_str = now_dt.to_rfc3339();
        let now = now_dt.timestamp();

        for (cid, name) in [
            ("ch-p15d-launch-1", "Launch One"),
            ("ch-p15d-launch-2", "Launch Two"),
        ] {
            engine
                .db()
                .upsert_livetv_channel(&LiveTvChannelRow {
                    id: cid.into(),
                    xc_stream_id: None,
                    channel_number: Some(2.0),
                    name: name.into(),
                    slug: cid.into(),
                    group_id: None,
                    logo_url_hint: None,
                    logo_cache_key: None,
                    epg_channel_id: None,
                    epg_match_mode: "none".into(),
                    dummy_epg_block_mins: 60,
                    timeshift_mins: 0,
                    stream_profile_id: Some("direct".into()),
                    is_hd: true,
                    is_favorite: false,
                    catchup_mode: None,
                    catchup_days: 0,
                    catchup_source_template: None,
                    enabled: true,
                    created_at: now_str.clone(),
                    updated_at: now_str.clone(),
                })
                .await
                .unwrap();
        }

        let make_row = |id: &str, cid: &str, title: &str, status: &str| LiveTvDvrRecordingRow {
            id: id.into(),
            channel_id: cid.into(),
            channel_name: cid.into(),
            epg_programme_id: None,
            rule_id: None,
            title: title.into(),
            subtitle: None,
            category: None,
            kind: "manual".into(),
            target_kind: "tv".into(),
            start_utc: now - 60,
            stop_utc: now + 600,
            pre_pad_mins: 0,
            post_pad_mins: 0,
            status: status.into(),
            temp_ts_path: None,
            output_path: None,
            bytes_written: 0,
            error_msg: None,
            created_at: now_str.clone(),
            updated_at: now_str.clone(),
        };

        // 1. Overlapping scheduled job on a channel with an active tuner reservation must not launch.
        engine
            .db()
            .upsert_livetv_dvr_recording(&make_row(
                "dvr-p15d-a",
                "ch-p15d-launch-1",
                "Show A",
                "recording",
            ))
            .await
            .unwrap();
        engine
            .db()
            .upsert_livetv_dvr_recording(&make_row(
                "dvr-p15d-b",
                "ch-p15d-launch-1",
                "Show B",
                "scheduled",
            ))
            .await
            .unwrap();
        let (_job_guard, _cap_guard) = {
            let mut g = ACTIVE_DVR_STATE.lock().unwrap();
            g.jobs.insert("dvr-p15d-a".into(), CancellationToken::new());
            g.capturing_channels
                .insert("ch-p15d-launch-1".into(), "dvr-p15d-a".into());
            (
                ActiveDvrGuard("dvr-p15d-a".into()),
                ActiveChannelCaptureGuard {
                    channel_id: "ch-p15d-launch-1".into(),
                    rec_id: "dvr-p15d-a".into(),
                },
            )
        };

        // 2. Cancelled scheduled recording and completed recording are preserved across ticks/stops.
        engine
            .db()
            .upsert_livetv_dvr_recording(&make_row(
                "dvr-p15d-c",
                "ch-p15d-launch-2",
                "Show C",
                "scheduled",
            ))
            .await
            .unwrap();
        engine
            .db()
            .upsert_livetv_dvr_recording(&make_row(
                "dvr-p15d-done",
                "ch-p15d-launch-2",
                "Completed Show",
                "completed",
            ))
            .await
            .unwrap();

        let stopped_c = engine
            .livetv_dvr_stop_recording("dvr-p15d-c")
            .await
            .unwrap();
        assert_eq!(stopped_c["stopped"], true);
        let stopped_done = engine
            .livetv_dvr_stop_recording("dvr-p15d-done")
            .await
            .unwrap();
        assert_eq!(stopped_done["stopped"], false);

        let app_cancel = CancellationToken::new();
        engine
            .launch_due_dvr_recordings_with_cancel(&app_cancel)
            .await;

        assert_eq!(
            engine
                .db()
                .get_livetv_dvr_recording("dvr-p15d-b")
                .await
                .unwrap()
                .unwrap()
                .status,
            "scheduled"
        );
        assert_eq!(
            engine
                .db()
                .get_livetv_dvr_recording("dvr-p15d-c")
                .await
                .unwrap()
                .unwrap()
                .status,
            "cancelled"
        );
        assert_eq!(
            engine
                .db()
                .get_livetv_dvr_recording("dvr-p15d-done")
                .await
                .unwrap()
                .unwrap()
                .status,
            "completed"
        );

        // 3. Shutdown/restart cancellation prevents launching due scheduled jobs.
        engine
            .db()
            .upsert_livetv_dvr_recording(&make_row(
                "dvr-p15d-d",
                "ch-p15d-launch-2",
                "Show D",
                "scheduled",
            ))
            .await
            .unwrap();
        app_cancel.cancel();
        engine
            .launch_due_dvr_recordings_with_cancel(&app_cancel)
            .await;
        assert_eq!(
            engine
                .db()
                .get_livetv_dvr_recording("dvr-p15d-d")
                .await
                .unwrap()
                .unwrap()
                .status,
            "scheduled"
        );
    }

    #[tokio::test]
    async fn dvr_immediate_normal_timer_and_module_shutdown_drain_owned_tasks_without_db_lock() {
        use monarr_core::Module;

        let dir = tempdir().unwrap();
        let engine = test_engine(LiveTvModuleConfig::default(), dir.path());
        let now_str = Utc::now().to_rfc3339();
        engine
            .db()
            .upsert_livetv_channel(&LiveTvChannelRow {
                id: "ch-p15d-drain-1".into(),
                xc_stream_id: None,
                channel_number: Some(3.0),
                name: "Drain TV".into(),
                slug: "ch-p15d-drain-1".into(),
                group_id: None,
                logo_url_hint: None,
                logo_cache_key: None,
                epg_channel_id: None,
                epg_match_mode: "none".into(),
                dummy_epg_block_mins: 60,
                timeshift_mins: 0,
                stream_profile_id: Some("direct".into()),
                is_hd: true,
                is_favorite: false,
                catchup_mode: None,
                catchup_days: 0,
                catchup_source_template: None,
                enabled: true,
                created_at: now_str.clone(),
                updated_at: now_str,
            })
            .await
            .unwrap();

        // Immediate normal timer (`record_now`) still launches right away.
        let scheduled = engine
            .livetv_dvr_schedule_recording(json!({
                "channel_id": "ch-p15d-drain-1",
                "title": "Immediate Drain Show",
                "record_now": true,
                "duration_mins": 5
            }))
            .await
            .unwrap();
        let rec_id = scheduled["id"].as_str().unwrap().to_string();
        assert_ne!(scheduled["status"], "scheduled");

        // Graceful drain cancels and awaits the owned task, releasing active guards and DB handle.
        engine.shutdown_dvr_tasks().await;
        assert!(!is_dvr_job_active(&rec_id));

        // Instant module shutdown with pre-cancelled token completes without orphan tasks.
        let cancel = CancellationToken::new();
        cancel.cancel();
        engine.run(cancel).await.unwrap();
        drop(engine);

        // Immediate reopen succeeds without database lock.
        let reopened = test_engine(LiveTvModuleConfig::default(), dir.path());
        assert!(reopened
            .db()
            .get_livetv_dvr_recording(&rec_id)
            .await
            .unwrap()
            .is_some());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dvr_recovery_links_verified_sports_marker_and_fails_closed_on_stale_or_ordinary() {
        use monarr_core::sports::{
            EventScheduleWindow, IncomingSportsEvent, ProviderId, ReplayOutcome, ReplayVariant,
            SportsEventRevision, SportsEventStatus,
        };
        use std::collections::BTreeSet;
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let remux_tool = dir.path().join("remux.sh");
        std::fs::write(
            &remux_tool,
            "#!/bin/sh\nin=\"\"\nout=\"\"\nprev=\"\"\nfor a in \"$@\"; do\n  if [ \"$prev\" = \"-i\" ]; then in=\"$a\"; fi\n  prev=\"$a\"\n  out=\"$a\"\ndone\ncp \"$in\" \"$out\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&remux_tool, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cfg = LiveTvModuleConfig {
            ffmpeg_bin: remux_tool.to_string_lossy().to_string(),
            ..Default::default()
        };
        let tv_root = dir.path().join("tv");
        let movie_root = dir.path().join("movies");
        let staging = dir.path().join("staging");
        let engine =
            test_engine(cfg, dir.path()).with_media_roots(movie_root, tv_root, staging.clone());

        let now_dt = Utc::now();
        let now_str = now_dt.to_rfc3339();
        engine
            .db()
            .upsert_livetv_channel(&LiveTvChannelRow {
                id: "ch-sports-rec".into(),
                xc_stream_id: None,
                channel_number: Some(11.0),
                name: "Sports Recovery TV".into(),
                slug: "ch-sports-rec".into(),
                group_id: None,
                logo_url_hint: None,
                logo_cache_key: None,
                epg_channel_id: None,
                epg_match_mode: "none".into(),
                dummy_epg_block_mins: 60,
                timeshift_mins: 0,
                stream_profile_id: Some("direct".into()),
                is_hd: true,
                is_favorite: false,
                catchup_mode: None,
                catchup_days: 0,
                catchup_source_template: None,
                enabled: true,
                created_at: now_str.clone(),
                updated_at: now_str.clone(),
            })
            .await
            .unwrap();

        let apply_event = |cid: ProviderId, rev: u64| {
            let eng = &engine;
            async move {
                let now = Utc::now();
                eng.livetv_sports_apply_event(IncomingSportsEvent {
                    canonical_id: cid,
                    catalog_item_id: "cat-sports-rec".into(),
                    catalog_node_id: "node-sports-rec".into(),
                    revision: SportsEventRevision {
                        revision: rev,
                        title: "City vs United".into(),
                        competition: "Premier League".into(),
                        home_competitor: Some("City".into()),
                        away_competitor: Some("United".into()),
                        doubleheader_game: None,
                        schedule: EventScheduleWindow::new(
                            now + chrono::Duration::minutes(30),
                            0,
                            Some("UTC".into()),
                            Some(120),
                        )
                        .unwrap(),
                        status: SportsEventStatus::Scheduled,
                        postponed_to_utc: None,
                        aliases: BTreeSet::new(),
                        source_updated_at: now,
                    },
                    recording_refs: Vec::new(),
                })
                .await
                .unwrap();
            }
        };

        let ev_pos = ProviderId::new("sportradar", "rec-pos").unwrap();
        let ev_stale = ProviderId::new("sportradar", "rec-stale").unwrap();
        let ev_unknown = ProviderId::new("sportradar", "rec-unknown").unwrap();
        apply_event(ev_pos.clone(), 1).await;
        apply_event(ev_stale.clone(), 1).await;
        apply_event(ev_stale.clone(), 2).await;

        let ts_dir = staging.join("dvr");
        std::fs::create_dir_all(&ts_dir).unwrap();

        let seed_interrupted = |id: &str, title: &str, subtitle: Option<&str>, payload: &[u8]| {
            let ts_path = ts_dir.join(format!("{id}.ts"));
            std::fs::write(&ts_path, payload).unwrap();
            LiveTvDvrRecordingRow {
                id: id.into(),
                channel_id: "ch-sports-rec".into(),
                channel_name: "Sports Recovery TV".into(),
                epg_programme_id: None,
                rule_id: None,
                title: title.into(),
                subtitle: subtitle.map(str::to_string),
                category: Some("Sports".into()),
                kind: "manual".into(),
                target_kind: "tv".into(),
                start_utc: 1_700_000_000,
                stop_utc: 1_700_007_200,
                pre_pad_mins: 0,
                post_pad_mins: 0,
                status: "remuxing".into(),
                temp_ts_path: Some(ts_path.to_string_lossy().into_owned()),
                output_path: None,
                bytes_written: i64::try_from(payload.len()).unwrap(),
                error_msg: None,
                created_at: now_str.clone(),
                updated_at: now_str.clone(),
            }
        };

        for row in [
            seed_interrupted(
                "dvr-sp-pos",
                "City vs United",
                Some("sports:sportradar:rec-pos@rev1:full_event"),
                b"SPORTS_POSITIVE_TS_BYTES",
            ),
            seed_interrupted(
                "dvr-sp-stale",
                "City vs United",
                Some("sports:sportradar:rec-stale@rev1:full_event"),
                b"SPORTS_STALE_TS_BYTES",
            ),
            seed_interrupted(
                "dvr-sp-unknown",
                "Unknown Match",
                Some("sports:sportradar:rec-unknown@rev1:full_event"),
                b"SPORTS_UNKNOWN_TS_BYTES",
            ),
            seed_interrupted("dvr-ord-1", "Ordinary Show", None, b"ORDINARY_TS_BYTES"),
        ] {
            engine.db().upsert_livetv_dvr_recording(&row).await.unwrap();
        }
        recover_interrupted_dvr_and_vod(&engine).await;

        // 1. Real recovery-positive: verified sports-marked capture fulfills calendar once.
        let pos_res = engine
            .livetv_dvr_recover_recording("dvr-sp-pos")
            .await
            .unwrap();
        assert_eq!(pos_res["status"], "completed");
        let pos_out = PathBuf::from(pos_res["output_path"].as_str().unwrap());
        assert_eq!(
            std::fs::read(&pos_out).unwrap(),
            b"SPORTS_POSITIVE_TS_BYTES"
        );

        let cal_pos = engine.livetv_sports_calendar().await.unwrap();
        let pos_rec = cal_pos.get(&ev_pos).unwrap();
        assert!(pos_rec.is_fulfilled());
        assert_eq!(pos_rec.replay_coverage.len(), 1);
        assert_eq!(
            pos_rec
                .full_event_coverage()
                .unwrap()
                .recording
                .recording_id,
            "dvr-sp-pos"
        );

        // Repeated recovery fails closed and repeated replay link is idempotent.
        assert!(engine
            .livetv_dvr_recover_recording("dvr-sp-pos")
            .await
            .is_err());
        assert_eq!(
            engine
                .livetv_sports_link_completed_recording("dvr-sp-pos")
                .await
                .unwrap(),
            ReplayOutcome::IdempotentReplay {
                approved_revision: 1,
                variant: ReplayVariant::FullEvent,
                fulfilled: true,
            }
        );
        assert_eq!(
            engine
                .livetv_sports_calendar()
                .await
                .unwrap()
                .get(&ev_pos)
                .unwrap()
                .replay_coverage
                .len(),
            1
        );

        // 2. Stale sports marker: DVR completes and preserves output file, calendar fails closed.
        let stale_res = engine
            .livetv_dvr_recover_recording("dvr-sp-stale")
            .await
            .unwrap();
        assert_eq!(stale_res["status"], "completed");
        let stale_out = PathBuf::from(stale_res["output_path"].as_str().unwrap());
        assert_eq!(std::fs::read(&stale_out).unwrap(), b"SPORTS_STALE_TS_BYTES");

        let cal_stale = engine.livetv_sports_calendar().await.unwrap();
        let stale_ev = cal_stale.get(&ev_stale).unwrap();
        assert!(!stale_ev.is_fulfilled());
        assert_eq!(stale_ev.replay_holds.len(), 1);

        // 3. Unknown sports marker and ordinary DVR: both complete with files intact, no calendar side effects.
        let unk_res = engine
            .livetv_dvr_recover_recording("dvr-sp-unknown")
            .await
            .unwrap();
        assert_eq!(unk_res["status"], "completed");
        let unk_out = PathBuf::from(unk_res["output_path"].as_str().unwrap());
        assert_eq!(std::fs::read(&unk_out).unwrap(), b"SPORTS_UNKNOWN_TS_BYTES");

        let ord_res = engine
            .livetv_dvr_recover_recording("dvr-ord-1")
            .await
            .unwrap();
        assert_eq!(ord_res["status"], "completed");
        let ord_out = PathBuf::from(ord_res["output_path"].as_str().unwrap());
        assert_eq!(std::fs::read(&ord_out).unwrap(), b"ORDINARY_TS_BYTES");

        let cal_final = engine.livetv_sports_calendar().await.unwrap();
        assert!(cal_final.get(&ev_unknown).is_none());
        assert!(cal_final.get(&ev_pos).unwrap().is_fulfilled());
        assert!(!cal_final.get(&ev_stale).unwrap().is_fulfilled());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn p15d_dvr_failed_remux_cleans_zero_byte_staging_and_retains_ts_for_recovery() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let remux_tool = dir.path().join("remux-p15d.sh");
        let mode_file = dir.path().join("remux-mode");
        std::fs::write(&mode_file, "zero").unwrap();
        std::fs::write(
            &remux_tool,
            format!(
                "#!/bin/sh\nin=\"\"\nout=\"\"\nprev=\"\"\nfor a in \"$@\"; do\n  if [ \"$prev\" = \"-i\" ]; then in=\"$a\"; fi\n  prev=\"$a\"\n  out=\"$a\"\ndone\nmode=$(cat \"{}\")\nif [ \"$mode\" = \"zero\" ]; then\n  : > \"$out\"\n  exit 0\nfi\ncp \"$in\" \"$out\"\n",
                mode_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&remux_tool, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cfg = LiveTvModuleConfig {
            ffmpeg_bin: remux_tool.to_string_lossy().to_string(),
            ..Default::default()
        };
        let tv_root = dir.path().join("tv");
        let movie_root = dir.path().join("movies");
        let staging = dir.path().join("staging");
        let engine =
            test_engine(cfg, dir.path()).with_media_roots(movie_root, tv_root, staging.clone());

        let now_dt = Utc::now();
        let now_str = now_dt.to_rfc3339();
        engine
            .db()
            .upsert_livetv_channel(&LiveTvChannelRow {
                id: "ch-p15d-remux".into(),
                xc_stream_id: None,
                channel_number: Some(4.0),
                name: "Remux TV".into(),
                slug: "ch-p15d-remux".into(),
                group_id: None,
                logo_url_hint: None,
                logo_cache_key: None,
                epg_channel_id: None,
                epg_match_mode: "none".into(),
                dummy_epg_block_mins: 60,
                timeshift_mins: 0,
                stream_profile_id: Some("direct".into()),
                is_hd: true,
                is_favorite: false,
                catchup_mode: None,
                catchup_days: 0,
                catchup_source_template: None,
                enabled: true,
                created_at: now_str.clone(),
                updated_at: now_str.clone(),
            })
            .await
            .unwrap();

        let dvr_staging = staging_dvr_dir(&engine);
        std::fs::create_dir_all(&dvr_staging).unwrap();
        let temp_ts = dvr_staging.join("dvr-p15d-zero.ts");
        let payload = b"SYNTHETIC_TS_PACKET_PAYLOAD";
        std::fs::write(&temp_ts, payload).unwrap();

        let rec = LiveTvDvrRecordingRow {
            id: "dvr-p15d-zero".into(),
            channel_id: "ch-p15d-remux".into(),
            channel_name: "Remux TV".into(),
            kind: "manual".into(),
            epg_programme_id: None,
            rule_id: None,
            title: "P15D Remux Show".into(),
            subtitle: None,
            category: Some("Movie".into()),
            target_kind: "movie".into(),
            start_utc: now_dt.timestamp() - 120,
            stop_utc: now_dt.timestamp() - 60,
            pre_pad_mins: 0,
            post_pad_mins: 0,
            status: "failed".into(),
            temp_ts_path: Some(temp_ts.to_string_lossy().into_owned()),
            output_path: None,
            bytes_written: i64::try_from(payload.len()).unwrap(),
            error_msg: Some("prior failure".into()),
            created_at: now_str.clone(),
            updated_at: now_str,
        };
        engine.db().upsert_livetv_dvr_recording(&rec).await.unwrap();

        // Zero-byte remux fails closed, cleans zero-byte staging file, and preserves .ts capture.
        assert!(engine
            .livetv_dvr_recover_recording("dvr-p15d-zero")
            .await
            .is_err());
        assert!(
            temp_ts.exists(),
            "retained TS capture must survive failed remux"
        );
        let leftover_mkvs: Vec<_> = std::fs::read_dir(&dvr_staging)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "mkv"))
            .collect();
        assert!(
            leftover_mkvs.is_empty(),
            "zero-byte staged remux file must be removed: {leftover_mkvs:?}"
        );
        assert!(engine
            .livetv_dvr_delete_recording("dvr-p15d-zero", true)
            .await
            .is_err());

        // Switching remux tool to healthy succeeds on recovery and registers once.
        std::fs::write(&mode_file, "ok").unwrap();
        let recovered = engine
            .livetv_dvr_recover_recording("dvr-p15d-zero")
            .await
            .unwrap();
        assert_eq!(recovered["status"], "completed");
        assert!(
            !temp_ts.exists(),
            "retained TS capture cleaned after verified recovery"
        );
        let out_path = PathBuf::from(recovered["output_path"].as_str().unwrap());
        assert_eq!(std::fs::read(&out_path).unwrap(), payload);
        assert_eq!(engine.db().list_media_files(None).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn move_file_into_place_and_entity_id_reject_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let allowed = dir.path().join("allowed");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&allowed).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let src = allowed.join("capture.tmp");
        std::fs::write(&src, b"payload").unwrap();

        assert!(move_file_into_place_under_roots(
            &src,
            &allowed.join("../outside/escape.mkv"),
            std::slice::from_ref(&allowed),
        )
        .await
        .is_err());
        assert!(crate::validate_livetv_entity_id("../escape").is_err());
        assert!(crate::validate_livetv_entity_id("a/b").is_err());
        assert!(crate::validate_livetv_entity_id("src-ok_1.2").is_ok());
    }

    #[test]
    fn dvr_rule_regex_cache_reuses_and_prunes_entries() {
        let lifecycle = DvrTaskLifecycle::new();
        let re1 = lifecycle
            .get_or_compile_rule_regex("rule-1", "^news.*$")
            .expect("valid regex");
        assert!(re1.is_match("News Hour"));
        assert!(lifecycle
            .inner
            .lock()
            .unwrap()
            .regex_cache
            .contains_key(&("rule-1".into(), "^news.*$".into())));

        let re1_cached = lifecycle
            .get_or_compile_rule_regex("rule-1", "^news.*$")
            .expect("cached regex");
        assert_eq!(re1_cached.as_str(), re1.as_str());

        let keep = vec![LiveTvDvrRuleRow {
            id: "rule-2".into(),
            name: "Other".into(),
            enabled: true,
            channel_id: None,
            title_regex: "sports".into(),
            category_filter: None,
            target_kind: "tv".into(),
            pre_pad_mins: 0,
            post_pad_mins: 0,
            keep_latest_n: 0,
            created_at: String::new(),
            updated_at: String::new(),
        }];
        lifecycle.prune_rule_regex_cache(&keep);
        assert!(!lifecycle
            .inner
            .lock()
            .unwrap()
            .regex_cache
            .contains_key(&("rule-1".into(), "^news.*$".into())));
    }
}

#[cfg(test)]
mod rule_tests;
#[cfg(test)]
mod tuner_tests;
