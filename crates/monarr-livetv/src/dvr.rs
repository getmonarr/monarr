//! Native Monarr Live TV DVR scheduler, MPEG-TS capture, FFmpeg remux, and crash recovery.

use crate::epg::resolve_programmes_for_channels;
use crate::proxy::web_player::resolve_buffered_ts_profile;
use crate::proxy::{ClientConnectMeta, SubscribeOutcome};
use crate::{opt_nonempty_str, LiveTvEngine};
use chrono::{DateTime, Utc};
use monarr_core::{MonarrError, MonarrEvent, Result};
use monarr_db::livetv::{LiveTvChannelRow, LiveTvDvrRecordingRow, LiveTvDvrRuleRow};
use monarr_kernel::ffmpeg::{build_dvr_remux_args, redact_ffmpeg_argv};
use regex::RegexBuilder;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

static ACTIVE_DVR_JOBS: LazyLock<Mutex<HashMap<String, CancellationToken>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct ActiveDvrGuard(String);

impl Drop for ActiveDvrGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = ACTIVE_DVR_JOBS.lock() {
            g.remove(&self.0);
        }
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
    let mut roots = vec![
        engine.movie_root().clone(),
        engine.tv_root().clone(),
        engine.staging_dir().clone(),
    ];
    if let Some(ref d) = engine.config().dvr_output_dir {
        roots.push(d.clone());
    }
    if let Some(ref d) = engine.config().vod_download_dir {
        roots.push(d.clone());
    }
    roots
}

/// Canonicalize `path` and remove it only if contained strictly within one of `allowed_roots`.
pub(crate) async fn remove_contained_file(path: &str, allowed_roots: &[PathBuf]) -> Result<bool> {
    let p = PathBuf::from(path);
    let roots = allowed_roots.to_vec();
    tokio::task::spawn_blocking(move || {
        if !p.exists() {
            return Ok(false);
        }
        let canon_target = std::fs::canonicalize(&p).map_err(|e| {
            MonarrError::Policy(format!(
                "cannot canonicalize media file '{}': {e}",
                p.display()
            ))
        })?;
        let mut contained = false;
        for root in &roots {
            if let Ok(canon_root) = std::fs::canonicalize(root) {
                if canon_target.starts_with(&canon_root) {
                    contained = true;
                    break;
                }
            }
        }
        if !contained {
            return Err(MonarrError::Policy(format!(
                "refusing to delete '{}' outside configured media roots",
                p.display()
            )));
        }
        if canon_target.is_file() {
            std::fs::remove_file(&canon_target)
                .map_err(|e| MonarrError::Internal(format!("remove file failed: {e}")))?;
            Ok(true)
        } else {
            Ok(false)
        }
    })
    .await
    .map_err(|e| MonarrError::Internal(format!("file removal task failed: {e}")))?
}

/// Atomically place a staged file into `dest`, falling back cleanly across mount boundaries.
pub(crate) async fn move_file_into_place(src: &Path, dest: &Path) -> Result<()> {
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|e| {
            MonarrError::Internal(format!("create output dir '{}': {e}", parent.display()))
        })?;
    }
    match tokio::fs::rename(src, dest).await {
        Ok(()) => Ok(()),
        Err(rename_err) => {
            let tmp_name = format!(
                ".{}.{}.tmp",
                dest.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
                &Uuid::new_v4().simple().to_string()[..8]
            );
            let local_tmp = dest
                .parent()
                .map(|p| p.join(&tmp_name))
                .unwrap_or_else(|| PathBuf::from(&tmp_name));
            if let Err(copy_err) = tokio::fs::copy(src, &local_tmp).await {
                let _ = tokio::fs::remove_file(&local_tmp).await;
                return Err(MonarrError::Internal(format!(
                    "failed to move staged file (rename: {rename_err}; copy: {copy_err})"
                )));
            }
            if let Err(fin_err) = tokio::fs::rename(&local_tmp, dest).await {
                let _ = tokio::fs::remove_file(&local_tmp).await;
                return Err(MonarrError::Internal(format!(
                    "failed finalizing staged copy '{}': {fin_err}",
                    dest.display()
                )));
            }
            let _ = tokio::fs::remove_file(src).await;
            Ok(())
        }
    }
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

/// Startup recovery: fail any interrupted active DVR/VOD jobs and clean stale temp files.
pub(crate) async fn recover_interrupted_dvr_and_vod(engine: &LiveTvEngine) {
    match engine.db().fail_interrupted_livetv_dvr_and_vod_jobs().await {
        Ok(stale_paths) => {
            let allowed = allowed_livetv_media_roots(engine);
            for p in stale_paths {
                let _ = remove_contained_file(&p, &allowed).await;
            }
        }
        Err(e) => {
            warn!(error = %e, "failed running DVR/VOD startup crash recovery");
        }
    }

    for sub in ["dvr", "vod"] {
        let dir = engine.staging_dir().join(sub);
        if let Ok(mut entries) = tokio::fs::read_dir(&dir).await {
            while let Ok(Some(ent)) = entries.next_entry().await {
                let p = ent.path();
                if p.extension()
                    .and_then(|s| s.to_str())
                    .is_some_and(|e| matches!(e, "ts" | "part" | "tmp" | "mkv" | "mp4"))
                {
                    let _ = tokio::fs::remove_file(&p).await;
                }
            }
        }
    }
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

        let target_kind = opt_nonempty_str(req.get("target_kind"))
            .map(|s| s.to_ascii_lowercase())
            .filter(|s| matches!(s.as_str(), "tv" | "movie" | "other"))
            .unwrap_or_else(|| "tv".into());

        let rec_title = title.unwrap_or_else(|| format!("{} Live Recording", channel.name));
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
        if now >= row.start_utc - row.pre_pad_mins * 60 {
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

        let tok_opt = { ACTIVE_DVR_JOBS.lock().ok().and_then(|g| g.get(id).cloned()) };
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
        let rec = self
            .db
            .get_livetv_dvr_recording(id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("DVR recording '{id}' not found")))?;

        if let Some(tok) = ACTIVE_DVR_JOBS.lock().ok().and_then(|g| g.get(id).cloned()) {
            tok.cancel();
        }

        let allowed = allowed_livetv_media_roots(self);
        let mut deleted_file = false;
        if delete_file {
            if let Some(ref p) = rec.output_path {
                deleted_file = remove_contained_file(p, &allowed).await?;
            }
        }
        if let Some(ref ts) = rec.temp_ts_path {
            let _ = remove_contained_file(ts, &allowed).await;
        }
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
        let name = opt_nonempty_str(req.get("name"))
            .ok_or_else(|| MonarrError::Parse("missing rule name".into()))?;
        let title_regex = opt_nonempty_str(req.get("title_regex"))
            .ok_or_else(|| MonarrError::Parse("missing title_regex".into()))?;
        RegexBuilder::new(&title_regex)
            .case_insensitive(true)
            .size_limit(256 * 1024)
            .build()
            .map_err(|e| MonarrError::Parse(format!("invalid title_regex '{title_regex}': {e}")))?;

        let channel_id = opt_nonempty_str(req.get("channel_id"));
        if let Some(ref cid) = channel_id {
            if self.db.get_livetv_channel(cid).await?.is_none() {
                return Err(MonarrError::NotFound(format!("channel '{cid}' not found")));
            }
        }

        let target_kind = opt_nonempty_str(req.get("target_kind"))
            .map(|s| s.to_ascii_lowercase())
            .filter(|s| matches!(s.as_str(), "tv" | "movie" | "other"))
            .unwrap_or_else(|| "tv".into());

        let now = Utc::now().to_rfc3339();
        let row = LiveTvDvrRuleRow {
            id,
            name,
            enabled: req.get("enabled").and_then(Value::as_bool).unwrap_or(true),
            channel_id,
            title_regex,
            category_filter: opt_nonempty_str(req.get("category_filter")),
            pre_pad_mins: req
                .get("pre_pad_mins")
                .and_then(Value::as_i64)
                .unwrap_or(self.cfg.dvr_default_pre_pad_mins)
                .clamp(0, 60),
            post_pad_mins: req
                .get("post_pad_mins")
                .and_then(Value::as_i64)
                .unwrap_or(self.cfg.dvr_default_post_pad_mins)
                .clamp(0, 60),
            target_kind,
            keep_latest_n: req
                .get("keep_latest_n")
                .and_then(Value::as_i64)
                .unwrap_or(0)
                .clamp(0, 500),
            created_at: now.clone(),
            updated_at: now,
        };
        self.db.upsert_livetv_dvr_rule(&row).await?;
        Ok(serde_json::to_value(&row).unwrap_or_else(|_| json!({ "id": row.id })))
    }

    pub async fn livetv_dvr_delete_rule(&self, id: &str) -> Result<Value> {
        let deleted = self.db.delete_livetv_dvr_rule(id).await?;
        Ok(json!({ "deleted": deleted }))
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
        if active_rules.is_empty() {
            return;
        }

        let Ok(all_channels) = self.db.list_livetv_channels_all().await else {
            return;
        };
        let enabled_channels: Vec<LiveTvChannelRow> =
            all_channels.into_iter().filter(|c| c.enabled).collect();
        if enabled_channels.is_empty() {
            return;
        }

        let now = Utc::now().timestamp();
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

        let existing = self
            .db
            .list_livetv_dvr_recordings(None)
            .await
            .unwrap_or_default();
        let mut seen_keys: HashSet<(String, i64)> = existing
            .iter()
            .map(|r| (r.channel_id.clone(), r.start_utc))
            .collect();
        let ch_map: HashMap<&str, &LiveTvChannelRow> = enabled_channels
            .iter()
            .map(|c| (c.id.as_str(), c))
            .collect();

        let mut created = 0usize;
        for rule in &active_rules {
            let Ok(re) = RegexBuilder::new(&rule.title_regex)
                .case_insensitive(true)
                .size_limit(256 * 1024)
                .build()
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
                for p in list {
                    if p.stop_utc <= now || !re.is_match(&p.title) {
                        continue;
                    }
                    if let Some(ref cf) = cat_filter {
                        let matches_cat = p
                            .category
                            .as_deref()
                            .is_some_and(|c| c.to_ascii_lowercase().contains(cf));
                        if !matches_cat {
                            continue;
                        }
                    }
                    if !seen_keys.insert((cid.clone(), p.start_utc)) {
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
                        created += 1;
                    }
                    if created >= 50 {
                        return;
                    }
                }
            }
        }
    }

    async fn launch_due_dvr_recordings(&self) {
        let dummy = CancellationToken::new();
        self.launch_due_dvr_recordings_with_cancel(&dummy).await;
    }

    async fn launch_due_dvr_recordings_with_cancel(&self, app_cancel: &CancellationToken) {
        let Ok(scheduled) = self.db.list_livetv_dvr_recordings(Some("scheduled")).await else {
            return;
        };
        let now = Utc::now().timestamp();
        for rec in scheduled {
            let win_start = rec.start_utc - rec.pre_pad_mins * 60;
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
            if now < win_start {
                continue;
            }
            let user_stop = {
                let Ok(mut g) = ACTIVE_DVR_JOBS.lock() else {
                    continue;
                };
                if g.contains_key(&rec.id) {
                    continue;
                }
                let tok = CancellationToken::new();
                g.insert(rec.id.clone(), tok.clone());
                tok
            };

            let staging = staging_dvr_dir(self);
            let temp_ts = staging.join(format!("{}.ts", rec.id));
            let _ = self
                .db
                .update_livetv_dvr_recording_progress(
                    &rec.id,
                    "recording",
                    Some(temp_ts.to_string_lossy().into_owned()),
                    None,
                    0,
                    None,
                )
                .await;

            let eng = self.clone();
            let app_tok = app_cancel.child_token();
            tokio::spawn(async move {
                execute_dvr_recording(eng, rec, temp_ts, user_stop, app_tok).await;
            });
        }
    }
}

async fn execute_dvr_recording(
    engine: LiveTvEngine,
    rec: LiveTvDvrRecordingRow,
    temp_ts: PathBuf,
    user_stop: CancellationToken,
    app_cancel: CancellationToken,
) {
    let _guard = ActiveDvrGuard(rec.id.clone());

    let res = run_dvr_capture_and_remux(&engine, &rec, &temp_ts, &user_stop, &app_cancel).await;

    let _ = tokio::fs::remove_file(&temp_ts).await;

    match res {
        Ok((final_path, final_bytes)) => {
            let final_str = final_path.to_string_lossy().into_owned();
            let _ = engine
                .db()
                .update_livetv_dvr_recording_progress(
                    &rec.id,
                    "completed",
                    None,
                    Some(final_str.clone()),
                    final_bytes,
                    None,
                )
                .await;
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
            let _ = engine
                .db()
                .update_livetv_dvr_recording_progress(
                    &rec.id,
                    "failed",
                    None,
                    None,
                    rec.bytes_written,
                    Some(err.to_string()),
                )
                .await;
        }
    }
}

async fn run_dvr_capture_and_remux(
    engine: &LiveTvEngine,
    rec: &LiveTvDvrRecordingRow,
    temp_ts: &Path,
    user_stop: &CancellationToken,
    app_cancel: &CancellationToken,
) -> Result<(PathBuf, i64)> {
    let channel = engine
        .db()
        .get_livetv_channel(&rec.channel_id)
        .await?
        .ok_or_else(|| MonarrError::NotFound("DVR channel no longer exists".into()))?;

    // Check upstream provider slot saturation and preempt lowest-priority live viewer if allowed.
    let bound = engine
        .db()
        .list_livetv_channel_bound_streams(&channel.id)
        .await?;
    if let Some(first_enabled) = bound.into_iter().find(|b| b.binding.enabled) {
        if let Some(src) = engine
            .db()
            .get_livetv_source(&first_enabled.stream.source_id)
            .await?
        {
            let max_conns = usize::try_from(src.max_connections.max(1)).unwrap_or(1);
            if !engine.hub().has_available_provider_slot(&src.id, max_conns)
                && engine.config().dvr_preempt_live_viewers
                && src.dvr_preempt_live
            {
                if let Some(kicked) = engine
                    .hub()
                    .preempt_lowest_priority_for_source(&src.id)
                    .await
                {
                    info!(
                        recording_id = %rec.id,
                        source_id = %src.id,
                        preempted_client = %kicked,
                        "preempted non-DVR viewer for scheduled DVR recording"
                    );
                    for _ in 0..15 {
                        if engine.hub().has_available_provider_slot(&src.id, max_conns) {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        }
    }

    let profile = resolve_buffered_ts_profile(engine, &channel).await?;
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

    let mut handle = match engine
        .hub()
        .subscribe_channel(&channel, &profile, client)
        .await?
    {
        SubscribeOutcome::Stream(h) => *h,
        SubscribeOutcome::Redirect(_) => {
            return Err(MonarrError::Policy(
                "DVR cannot record from redirect-only stream profile".into(),
            ));
        }
    };

    if let Some(parent) = temp_ts.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| MonarrError::Internal(format!("create staging dvr dir: {e}")))?;
    }
    let mut file = tokio::fs::File::create(temp_ts)
        .await
        .map_err(|e| MonarrError::Internal(format!("create temp DVR TS file: {e}")))?;

    let stop_at = rec.stop_utc + rec.post_pad_mins * 60;
    let mut bytes_written: i64 = 0;
    let mut last_db_sync = Instant::now();
    let mut wall_tick = tokio::time::interval(Duration::from_secs(2));
    wall_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;
            _ = app_cancel.cancelled() => {
                drop(file);
                drop(handle);
                return Err(MonarrError::Internal("recording interrupted by shutdown".into()));
            }
            _ = user_stop.cancelled() => {
                debug!(recording_id = %rec.id, bytes_written, "DVR stopped early by user; proceeding to remux");
                break;
            }
            _ = wall_tick.tick() => {
                if Utc::now().timestamp() >= stop_at {
                    break;
                }
            }
            chunk_opt = handle.next_chunk() => {
                match chunk_opt {
                    Some(bytes) => {
                        file.write_all(&bytes)
                            .await
                            .map_err(|e| MonarrError::Internal(format!("write DVR TS: {e}")))?;
                        bytes_written = bytes_written.saturating_add(i64::try_from(bytes.len()).unwrap_or(0));
                        if last_db_sync.elapsed() >= Duration::from_secs(5) {
                            last_db_sync = Instant::now();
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
                    None => break,
                }
            }
        }
        if Utc::now().timestamp() >= stop_at {
            break;
        }
    }

    file.flush()
        .await
        .map_err(|e| MonarrError::Internal(format!("flush DVR TS: {e}")))?;
    drop(file);
    drop(handle);

    if bytes_written <= 0 {
        return Err(MonarrError::Network(
            "no MPEG-TS bytes captured before recording ended".into(),
        ));
    }

    // Remux `.ts` -> `.mkv` or `.mp4` in staging, then place cleanly in library folder.
    let remux_ext = if engine.config().dvr_remux_format.eq_ignore_ascii_case("mp4") {
        "mp4"
    } else {
        "mkv"
    };
    let staged_out = staging_dvr_dir(engine).join(format!("{}.{remux_ext}", rec.id));
    let _ = engine
        .db()
        .update_livetv_dvr_recording_progress(&rec.id, "remuxing", None, None, bytes_written, None)
        .await;

    let args = build_dvr_remux_args(temp_ts, &staged_out);
    debug!(
        bin = %engine.config().ffmpeg_bin,
        argv = ?redact_ffmpeg_argv(&args),
        "remuxing DVR TS recording"
    );
    let mut cmd = Command::new(&engine.config().ffmpeg_bin);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let out = cmd.output().await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            MonarrError::Config(format!(
                "ffmpeg binary '{}' not found for DVR remux",
                engine.config().ffmpeg_bin
            ))
        } else {
            MonarrError::Internal(format!("DVR remux spawn error: {e}"))
        }
    })?;

    if !out.status.success() {
        let _ = tokio::fs::remove_file(&staged_out).await;
        let stderr = String::from_utf8_lossy(&out.stderr);
        let snippet: String = stderr.chars().take(240).collect();
        return Err(MonarrError::Internal(format!(
            "ffmpeg DVR remux failed ({}): {snippet}",
            out.status
        )));
    }

    let final_bytes = tokio::fs::metadata(&staged_out)
        .await
        .map(|m| i64::try_from(m.len()).unwrap_or(bytes_written))
        .unwrap_or(bytes_written);

    let base_root = engine.config().dvr_output_dir.clone().unwrap_or_else(|| {
        if rec.target_kind.eq_ignore_ascii_case("movie") {
            engine.movie_root().join("DVR")
        } else {
            engine.tv_root().join("DVR")
        }
    });
    let channel_dir = sanitize_media_component(&channel.name, "LiveTV");
    let dest_dir = base_root.join(channel_dir);
    let ts_dt = DateTime::<Utc>::from_timestamp(rec.start_utc, 0).unwrap_or_else(Utc::now);
    let stem = format!(
        "{} - {}",
        sanitize_media_component(&rec.title, "Recording"),
        ts_dt.format("%Y-%m-%d %H%M")
    );
    let final_path = ensure_unique_dest_path(&dest_dir, &stem, remux_ext, &rec.id);

    if let Err(e) = move_file_into_place(&staged_out, &final_path).await {
        let _ = tokio::fs::remove_file(&staged_out).await;
        return Err(e);
    }

    Ok((final_path, final_bytes))
}
