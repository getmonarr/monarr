//! A series is a reviewed set of existing files. The UI can only confirm
//! the server's selection, never supply paths, job payloads or ownership.
use super::*;
use crate::subtitle_module::{list_item_tracks, FileTrackListing};
use monarr_db::rusqlite::{Connection, TransactionBehavior};
use monarr_db::{MediaFileEntry, PostprocessJobV2Row};
use std::collections::HashMap;

#[derive(Deserialize)]
struct Options {
    language: String,
    model: String,
    audio_track: u64,
    dry_run: bool,
    #[serde(default)]
    confirm: bool,
    selection: Option<String>,
}

fn db_error(err: monarr_db::rusqlite::Error) -> MonarrError {
    MonarrError::Database(err.to_string())
}

fn stale() -> MonarrError {
    MonarrError::Policy(
        "The show or queue changed. Review the updated selection before starting.".into(),
    )
}

pub(crate) fn pending(conn: &Connection, item: &str, lang: &str) -> Result<HashSet<String>> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT media_file_id,json_extract(detail_json,'$.language')
            FROM postprocess_jobs WHERE catalog_item_id=?1
            AND module_id='subtitles' AND dry_run=0 AND media_file_id IS NOT NULL
            AND status IN ('queued','running','retry_wait')
            AND json_extract(detail_json,'$.action') IN ('youtube_captions','transcribe_audio')
            AND json_type(detail_json,'$.language')='text'",
        )
        .map_err(db_error)?;
    // Older jobs and remote captions may use a language alias for the
    // same local sidecar. Keep the provider's code intact in the job.
    let target = normalize_lang_code(lang);
    let mut rows = stmt.query([item]).map_err(db_error)?;
    let mut files = HashSet::new();
    while let Some(row) = rows.next().map_err(db_error)? {
        let code: String = row.get(1).map_err(db_error)?;
        if normalize_lang_code(&code) == target {
            files.insert(row.get(0).map_err(db_error)?);
        }
    }
    Ok(files)
}

fn matches(language: Option<&str>, forced: bool, target: &str) -> bool {
    !forced && language.is_some_and(|lang| normalize_lang_code(lang) == target)
}

pub(in crate::postprocess) async fn already_covered(
    db: &Database,
    file: &str,
    path: &Path,
    lang: &str,
) -> Result<bool> {
    let lang = normalize_lang_code(lang);
    if discover_all_sidecars(path)
        .iter()
        .any(|s| matches(s.language.as_deref(), s.forced, &lang))
    {
        return Ok(true);
    }
    // Unknown built-in tracks are probed only on the worker, after verification.
    let current = probe_embedded_tracks_cached(db, file, path).await?;
    Ok(current
        .tracks
        .iter()
        .any(|s| matches(s.language.as_deref(), s.forced, &lang)))
}

fn destination(path: &Path, lang: &str) -> Option<PathBuf> {
    let stem = path.file_stem()?.to_str()?;
    let target = path.with_file_name(canonical_sidecar_filename(stem, lang, false, false, "srt"));
    validate_sidecar_target_path(path, &target).ok()
}

#[derive(Default)]
struct Plan {
    existing: usize,
    unavailable: usize,
    pending: usize,
    unchecked: usize,
    targets: Vec<(MediaFileEntry, String)>,
}

impl Plan {
    fn review(
        files: Vec<FileTrackListing>,
        current: HashMap<String, MediaFileEntry>,
        pending: &HashSet<String>,
        lang: &str,
    ) -> Self {
        let mut plan = Self::default();
        let targets: Vec<_> = files
            .iter()
            .map(|entry| destination(&entry.file.path, lang))
            .collect();
        let mut owners = HashMap::new();
        for dest in targets.iter().flatten() {
            *owners.entry(dest).or_insert(0) += 1;
        }
        for (entry, dest) in files.into_iter().zip(&targets) {
            let f = entry.file;
            if entry
                .sidecars
                .iter()
                .any(|s| matches(s.language.as_deref(), s.forced, lang))
                || entry.probe.as_ref().is_some_and(|p| {
                    p.tracks
                        .iter()
                        .any(|s| matches(s.language.as_deref(), s.forced, lang))
                })
            {
                plan.existing += 1;
                continue;
            }
            if pending.contains(&f.id) {
                plan.pending += 1;
                continue;
            }
            // The normal worker will still verify the owner's bytes, revision,
            // admission and write permission. Display evidence alone cannot grant access.
            let ready = current.get(&f.id).is_some_and(|v| {
                v.catalog_item_id == f.catalog_item_id
                    && v.path == f.path
                    && v.size_bytes == f.size_bytes
                    && v.dev == f.dev
                    && v.ino == f.ino
            }) && dest.as_ref().is_some_and(|path| {
                owners.get(path) == Some(&1)
                    && path
                        .symlink_metadata()
                        .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            });
            let Some(revision) = subtitle_file_revision(&f.path).filter(|_| ready) else {
                plan.unavailable += 1;
                continue;
            };
            plan.unchecked += usize::from(entry.probe.is_none());
            plan.targets.push((f, revision));
        }
        plan.targets.sort_by(|a, b| a.0.id.cmp(&b.0.id));
        plan
    }

    fn digest(&self, item: &str, options: &Options) -> Result<String> {
        let files = self
            .targets
            .iter()
            .map(|(f, rev)| (&f.id, &f.path, rev))
            .collect::<Vec<_>>();
        let key = serde_json::to_vec(&(
            item,
            &options.language,
            &options.model,
            options.audio_track,
            self.existing,
            self.pending,
            self.unavailable,
            self.unchecked,
            files,
        ))
        .map_err(|e| MonarrError::Internal(e.to_string()))?;
        Ok(sha256_hex(&key))
    }

    fn jobs(&self, options: &Options) -> Vec<PostprocessJobV2Row> {
        let now = Utc::now();
        self.targets.iter().map(|(file,revision)| {
            let mut job=PostprocessJobV2Row::from(monarr_db::PostprocessJobRow {
                id:format!("sub-show-{}",uuid::Uuid::new_v4().simple()),
                catalog_item_id:file.catalog_item_id.clone(),
                media_file_id:Some(file.id.clone()),
                module_id:"subtitles".into(),
                job_kind:PostProcessJobKind::SubtitleFetch.as_str().into(),
                status:"queued".into(),
                inode_lock_checked:true,
                dry_run:false,
                detail_json:json!({"action":"transcribe_audio","series":true,
                    "language":options.language,"audio_track":options.audio_track,"model":options.model,
                    "file_revision":revision}),
                created_at:now,updated_at:now,
            });
            job.max_attempts=1;
            job
        }).collect()
    }
}

/// Preview is read-only. Confirmation recomputes the selection then admits
/// the full set or none in a single queue transaction. No per-video hashes
/// or provider lookups run on the web request.
pub async fn transcribe_show(db: &Database, item: &str, req: &Value) -> Result<Value> {
    let mut options: Options = serde_json::from_value(req.clone()).map_err(|_| {
        MonarrError::Parse("Choose a language, model, audio track and preview mode.".into())
    })?;
    if req["action"] != "transcribe_show"
        || req.get("media_file_id").is_some()
        || options.dry_run == options.confirm
        || (!options.dry_run && options.selection.is_none())
    {
        return Err(MonarrError::Parse(
            "Review the show and confirm the selection first.".into(),
        ));
    }
    if !db
        .get_catalog_item(item)
        .await?
        .is_some_and(|c| c.kind == MediaKind::Tv)
    {
        return Err(MonarrError::NotFound("Show not found.".into()));
    }
    options.language = check_language(&options.language)?;
    check_whisper(&options.model, options.audio_track, &options.language)?;
    let files = list_item_tracks(db, item).await?;
    let ids = files.iter().map(|f| f.file.id.clone()).collect::<Vec<_>>();
    let current = db.monarr_revision_badges(&ids).await?;
    let cid = item.to_string();
    let lang = options.language.clone();
    let busy = db.with_conn(move |conn| pending(conn, &cid, &lang)).await?;
    let lang = options.language.clone();
    let plan = tokio::task::spawn_blocking(move || Plan::review(files, current, &busy, &lang))
        .await
        .map_err(|e| MonarrError::Internal(e.to_string()))?;
    let digest = plan.digest(item, &options)?;
    let mut result = json!({"dry_run":options.dry_run,"selection":digest,"total":ids.len(),
        "existing":plan.existing,"pending":plan.pending,"unavailable":plan.unavailable,
        "eligible":plan.targets.len(),"unchecked":plan.unchecked,"queued":0});
    if options.dry_run {
        return Ok(result);
    }
    if options.selection.as_deref() != Some(&digest) || plan.targets.is_empty() {
        return Err(stale());
    }
    let item = item.to_owned();
    let jobs = plan.jobs(&options);
    let queued = db
        .with_conn(move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db_error)?;
            // Serialize against other confirmations and individual caption jobs
            // targeting the same language, even if the chosen model differs.
            let active = pending(&tx, &item, &options.language)?;
            {
                let mut current = tx
                    .prepare_cached(
                        "SELECT EXISTS(SELECT 1 FROM media_files f
                   JOIN catalog_items c ON c.id=f.catalog_item_id
                   JOIN media_file_revisions r ON r.media_file_id=f.id
                   WHERE f.id=?1 AND f.catalog_item_id=?2 AND c.kind='tv' AND f.superseded=0
                     AND f.path=?3 AND f.size_bytes=?4 AND f.dev=?5 AND f.ino=?6)",
                    )
                    .map_err(db_error)?;
                for (f, _) in plan.targets {
                    if active.contains(&f.id)
                        || !current
                            .query_row(
                                params![
                                    f.id,
                                    item,
                                    f.path.to_string_lossy(),
                                    f.size_bytes as i64,
                                    f.dev as i64,
                                    f.ino as i64
                                ],
                                |r| r.get::<_, bool>(0),
                            )
                            .map_err(db_error)?
                    {
                        return Err(stale());
                    }
                }
            }
            let count = Database::enqueue_postprocess_jobs_tx(&tx, &jobs)?;
            if count != jobs.len() {
                return Err(stale());
            }
            tx.commit().map_err(db_error)?;
            Ok(count)
        })
        .await?;
    result["queued"] = json!(queued);
    Ok(result)
}
