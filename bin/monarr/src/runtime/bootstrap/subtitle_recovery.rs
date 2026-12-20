//! Opt-in local recovery. Only the administrator's isolated read-only inbox
//! can attest a legacy digest. No remote caller or catalog field supplies it.
//! Publish a private <sha256>.json by atomic rename, remove to pause intake.
use super::{MediaKind, ModuleId, ModuleState, MonarrError, MonarrRuntime, Result};
use monarr_postprocess::{
    legacy_subtitles::{
        recovery_languages, refresh_trusted_guarded, validate_selection, Policy, Selection,
    },
    providers::{list_subtitle_provider_states, resolve_effective_profile_for_item},
    SubtitleProvider,
};
use rustix::fs::{fstatvfs, openat, Mode, OFlags, StatVfsMountFlags};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::Read,
    os::unix::fs::MetadataExt,
    path::Path,
    sync::Arc,
    time::Duration,
};

const INBOX: &str = "/run/monarr-subtitle-recovery";
const ACTION: &str = "scan_subtitles";

fn rejected() -> MonarrError {
    MonarrError::Policy("invalid private subtitle recovery manifest".into())
}

fn decode(name: &str, bytes: &[u8]) -> Result<Vec<Selection>> {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    if name != format!("{}.json", hex::encode(digest)) || bytes.len() > 256 * 1024 {
        return Err(rejected());
    }
    let batch = serde_json::from_slice::<Vec<Selection>>(bytes).map_err(|_| rejected())?;
    validate_selection(&batch)?;
    Ok(batch)
}

fn private(file: &File, dir: bool) -> Result<()> {
    let m = file.metadata().map_err(|_| rejected())?;
    let egid = rustix::process::getegid().as_raw();
    // Permit root-owned 0700/0600 or 0750/0640 readable by our effective GID;
    // still forbid world access and any non-root write bits on a RDONLY mount.
    let mode_ok = (m.mode() & 0o007 == 0)
        && (m.mode() & 0o020 == 0)
        && ((m.mode() & 0o050 == 0) || m.gid() == egid);
    if m.uid() != 0
        || !mode_ok
        || !(if dir {
            m.is_dir()
        } else {
            m.is_file() && m.nlink() == 1
        })
        || !fstatvfs(file)
            .map_err(|_| rejected())?
            .f_flag
            .contains(StatVfsMountFlags::RDONLY)
    {
        return Err(rejected());
    }
    Ok(())
}

fn load(name: &str) -> Result<Vec<Selection>> {
    let flags = OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::RDONLY;
    let dir = File::from(
        rustix::fs::open(INBOX, flags | OFlags::DIRECTORY, Mode::empty())
            .map_err(|_| rejected())?,
    );
    private(&dir, true)?;
    let file = File::from(openat(&dir, name, flags, Mode::empty()).map_err(|_| rejected())?);
    private(&file, false)?;
    let mut bytes = Vec::new();
    file.take(256 * 1024 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| rejected())?;
    decode(name, &bytes)
}

// A future retry is not a running search. Continue with other ready providers,
// but cap deferred work at one batch to avoid a stampede when backoff ends.
fn intake_busy(c: &monarr_db::rusqlite::Connection) -> Result<bool> {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM postprocess_jobs WHERE module_id='subtitles'
         AND dry_run=0 AND (status IN ('queued','running') OR
           (status='retry_wait' AND coalesce(julianday(next_run_at),0)<=julianday('now'))))
         OR EXISTS(SELECT 1 FROM postprocess_jobs WHERE module_id='subtitles'
         AND dry_run=0 AND status='retry_wait' LIMIT 1 OFFSET 99)",
        [],
        |r| r.get(0),
    )
    .map_err(|_| MonarrError::Database("subtitle intake check failed".into()))
}

// Return false without advancing when the system is busy or cannot search.
// Keep at most one live subtitle job in flight from this recovery loop.
async fn admit(
    rt: &Arc<MonarrRuntime>,
    providers: &[Arc<dyn SubtitleProvider>],
    name: &str,
    selected: &Selection,
    index: usize,
    total: usize,
) -> Result<bool> {
    if rt.config.read().await.general.lock_runtime_mutations {
        return Ok(false);
    }
    let Ok(_transition) = rt.try_acquire_transition_read_gate(ACTION) else {
        return Ok(false);
    };
    let Some(item) = rt.db.get_catalog_item(&selected.catalog_item_id).await? else {
        return Ok(true);
    };
    if !item.monitored || !matches!(item.kind, MediaKind::Tv | MediaKind::Movie) {
        return Ok(true);
    }
    let catalog = item.kind.catalog_module()?;
    let modules = rt.registry.list().await;
    if ![ModuleId::MediaSubtitles, catalog].iter().all(|id| {
        modules
            .iter()
            .any(|d| d.id == *id && d.enabled && d.state == ModuleState::Running)
    }) {
        return Ok(false);
    }
    match rt
        .ensure_mutations_allowed_for_kind(item.kind, ACTION)
        .await
    {
        Ok(()) => {}
        Err(MonarrError::Policy(_)) => return Ok(false),
        Err(err) => return Err(err),
    }
    #[cfg(feature = "plex")]
    if rt.plex.should_defer_maintenance().is_some() {
        return Ok(false);
    }
    if rt.db.with_conn(|c| intake_busy(c)).await? {
        return Ok(false);
    }
    let states = list_subtitle_provider_states(&rt.db).await?;
    let cfg = rt.config.read().await.arr.subtitles.clone();
    let now = chrono::Utc::now();
    let ready = providers
        .iter()
        .filter(|p| {
            if !p.is_configured()
                || (item.kind == MediaKind::Movie && !p.supports_movies())
                || (item.kind == MediaKind::Tv && !p.supports_episodes())
            {
                return false;
            }
            let state = states
                .iter()
                .find(|s| s.provider.eq_ignore_ascii_case(p.id()));
            state.map_or_else(
                || {
                    cfg.providers
                        .iter()
                        .find(|s| s.id.eq_ignore_ascii_case(p.id()))
                        .is_none_or(|s| s.enabled)
                },
                |s| {
                    s.enabled
                        && s.backoff_until.is_none_or(|until| until <= now)
                        && (s.daily_remaining.is_none_or(|left| left > 0)
                            || s.daily_reset_at.is_some_and(|at| at <= now))
                },
            )
        })
        .count();
    if ready == 0 || !cfg.enabled || !cfg.live_enabled {
        return Ok(false);
    }
    let Some(languages) = resolve_effective_profile_for_item(&rt.db, &item.id)
        .await?
        .as_ref()
        .and_then(recovery_languages)
    else {
        tracing::info!(
            index,
            total,
            profile_deferred = 1,
            "subtitle recovery intake"
        );
        return Ok(true);
    };
    let policy = Policy {
        languages,
        enabled: cfg.enabled,
        live_enabled: cfg.live_enabled,
        providers_enabled: ready,
    };
    let weak = Arc::downgrade(rt);
    let receipt = Path::new(INBOX).join(name);
    let permitted = Arc::new(move || {
        weak.upgrade().is_some_and(|rt| {
            !rt.core_cancel.is_cancelled()
                && receipt.is_file()
                && rt.gate(ModuleId::MediaSubtitles).is_ok()
                && rt.gate(catalog).is_ok()
                && rt.config.try_read().is_ok_and(|c| {
                    !c.general.lock_runtime_mutations
                        && c.arr.subtitles.enabled
                        && c.arr.subtitles.live_enabled
                        && c.general
                            .mutation_policy()
                            .ensure_allowed(item.kind, ACTION)
                            .is_ok()
                })
        })
    });
    let (library_root, ffprobe_bin) = {
        let full = rt.config.read().await;
        let root = match item.kind {
            MediaKind::Tv => Some(full.media.tv_root.clone()),
            MediaKind::Movie => Some(full.media.movie_root.clone()),
            _ => None,
        }
        .filter(|p| !p.as_os_str().is_empty() && item.root_path.starts_with(p))
        .or_else(|| {
            full.storage
                .media_roots
                .iter()
                .find(|p| item.root_path.starts_with(p))
                .cloned()
        })
        .or_else(|| full.storage.media_roots.first().cloned())
        .unwrap_or_else(|| item.root_path.clone());
        let ffprobe = if full.media.ffprobe_bin.trim().is_empty() {
            std::path::PathBuf::from("ffprobe")
        } else {
            std::path::PathBuf::from(full.media.ffprobe_bin.trim())
        };
        (root, ffprobe)
    };
    let report = refresh_trusted_guarded(
        &rt.db,
        std::slice::from_ref(selected),
        &library_root,
        &ffprobe_bin,
        &policy,
        permitted,
    )
    .await?;
    if report.queued > 0 {
        rt.postprocess_worker.wakeup_handle().notify_one();
    }
    if report.queued + report.reverified > 0 {
        rt.wanted_subtitles_cache.invalidate();
    }
    tracing::info!(
        index,
        total,
        verified = report.reverified,
        queued = report.queued,
        satisfied = report.satisfied,
        probe_deferred = report.probe_deferred,
        ineligible = report.ineligible,
        profile_deferred = report.profile_deferred,
        upgrade_deferred = report.upgrade_deferred,
        "subtitle recovery intake"
    );
    Ok(true)
}

pub(super) async fn run(rt: Arc<MonarrRuntime>, providers: Vec<Arc<dyn SubtitleProvider>>) {
    let mut finished = HashSet::<String>::new();
    let mut cursors = HashMap::<String, usize>::new();
    let mut last_deferred = String::new();
    let mut wait = 5;
    loop {
        tokio::select! {
            _ = rt.core_cancel.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_secs(wait)) => {}
        }
        wait = 10;
        let Ok(entries) = std::fs::read_dir(INBOX) else {
            continue;
        };
        let Some(name) = entries
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|name| name.len() == 69 && name.ends_with(".json") && !finished.contains(name))
            .min_by_key(|n| (n <= &last_deferred, n.clone()))
        else {
            continue;
        };
        let Ok(batch) = load(&name) else {
            tracing::warn!("rejected untrusted subtitle recovery manifest");
            finished.insert(name);
            continue;
        };
        let index = cursors.get(&name).copied().unwrap_or_default();
        match admit(
            &rt,
            &providers,
            &name,
            &batch[index],
            index + 1,
            batch.len(),
        )
        .await
        {
            Ok(true) if index + 1 == batch.len() => {
                cursors.remove(&name);
                finished.insert(name);
                tracing::info!(count = batch.len(), "subtitle recovery batch inspected");
            }
            Ok(true) => {
                cursors.insert(name, index + 1);
                wait = 5;
            }
            Ok(false) => {
                last_deferred = name;
            }
            Err(_) => {
                // No automatic retry of a potentially committed transition.
                tracing::warn!(index = index + 1, "subtitle recovery batch held for review");
                cursors.remove(&name);
                finished.insert(name);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ready_work_can_pass_a_sleeping_retry_but_not_a_busy_or_full_queue() {
        let db = monarr_db::rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE postprocess_jobs(module_id TEXT, dry_run INTEGER,status TEXT,next_run_at TEXT);
         INSERT INTO postprocess_jobs VALUES ('subtitles',0,'retry_wait','2999-01-01'),('subtitles',1,'queued',NULL),
             ('other',0,'running',NULL)").unwrap();
        assert!(!intake_busy(&db).unwrap());
        for status in ["running", "queued", "retry_wait"] {
            db.execute(
                "UPDATE postprocess_jobs SET status=?1,next_run_at='2000-01-01' WHERE rowid=1",
                [status],
            )
            .unwrap();
            assert!(intake_busy(&db).unwrap());
        }
        db.execute_batch(
            "UPDATE postprocess_jobs SET next_run_at='2999-01-01' WHERE rowid=1;
         WITH RECURSIVE x(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM x WHERE i<98)
         INSERT INTO postprocess_jobs SELECT 'subtitles',0,'retry_wait','2999-01-01' FROM x;",
        )
        .unwrap();
        assert!(!intake_busy(&db).unwrap());
        db.execute_batch(
            "INSERT INTO postprocess_jobs SELECT * FROM postprocess_jobs WHERE rowid=1;",
        )
        .unwrap();
        assert!(intake_busy(&db).unwrap());
    }

    #[test]
    fn manifest_is_content_bound_and_rejects_duplicate_files() {
        let row = serde_json::json!({"media_file_id":"file","catalog_item_id":"owner",
            "sha256":"a".repeat(64),"stat_token":"1:2:3:4:5:6:7"});
        let name = |b: &[u8]| {
            format!(
                "{}.json",
                hex::encode(ring::digest::digest(&ring::digest::SHA256, b))
            )
        };
        let bytes = serde_json::to_vec(&[&row]).unwrap();
        assert!(decode(&name(&bytes), &bytes).is_ok());
        let duplicate = serde_json::to_vec(&[&row, &row]).unwrap();
        assert!(decode(&name(&bytes), &duplicate).is_err());
        assert!(decode(&name(&duplicate), &duplicate).is_err());
    }
}
