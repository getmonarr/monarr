//! Find and delete originals that a verified copy at the saved resolution has
//! replaced, across the whole library. One reviewed list becomes one job. The
//! job repeats every safety check for each file, so a long run needs no open
//! page and can stop between any two files.
use super::automation::snapshot_preferences;
use super::*;
use chrono::{DateTime, Utc};
use futures::StreamExt;
use monarr_core::{compute_policy_digest, BatchReviewReceipt, ReviewScopeKind};
use monarr_guardian::{
    seeding::{SeedInventory, SeedStatus},
    CleanupSession, FleetPayloadBlocker, ReviewedDeleteError, ReviewedOriginal, ReviewedRequest,
    StoragePolicy,
};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const SCOPE: ReviewScopeKind = ReviewScopeKind::LibraryCleanup;
const MAX_FILES: usize = 5_000;
const MAX_PROBLEMS: usize = 200;
const MAX_FILES_PER_GROUP: usize = 50;
const STANDALONE_CONCURRENCY: usize = 3;

#[derive(serde::Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Review {
        file_ids: Vec<String>,
    },
    Delete {
        file_ids: Vec<String>,
        review_digest: String,
        confirm_permanent: bool,
    },
    Status,
    Reconcile,
    Stop,
    Dismiss,
}

/// Where the original's data is shared, and so what has to happen first.
#[derive(Clone, Debug, PartialEq)]
enum Place {
    Alone,
    Torrent(String),
}

struct Row<'a> {
    file: &'a Video,
    keep: &'a Video,
    seeds: Vec<SeedStatus>,
    verified: bool,
    same_resolution: bool,
    /// The original's own subtitle files, which go with it.
    subtitles: Vec<std::path::PathBuf>,
    outcome: std::result::Result<(Place, String), String>,
}

impl Row<'_> {
    fn label(&self) -> Value {
        json!({"id":self.file.id,"title":self.file.title,"episode":self.file.episode})
    }

    fn reviewed_file(&self) -> Option<Value> {
        self.outcome.as_ref().ok()?;
        let mut row = self.label();
        row["path"] = json!(self.file.path);
        row["keep_path"] = json!(self.keep.path);
        row["subtitles"] = json!(self.subtitles);
        Some(row)
    }

    fn describe(&self) -> Value {
        let file = |f: &Video| json!({"id":f.id,"path":f.path,"bytes":f.bytes,"resolution":resolution(f.px)});
        let mut row = file(self.file);
        row["item_id"] = json!(self.file.item);
        row["title"] = json!(self.file.title);
        row["episode"] = json!(self.file.episode);
        row["age_days"] = json!(self.file.age_days);
        row["keep"] = file(self.keep);
        row["verified"] = json!(self.verified);
        row["match_kind"] = json!(if self.same_resolution {
            "same_resolution"
        } else {
            "target"
        });
        row["ready"] = json!(self.outcome.is_ok());
        row["reason"] = json!(self.outcome.as_ref().err());
        row["subtitles"] = json!(self.subtitles);
        row["torrent"] = json!(self.seeds.first().map(|s| s.transfer_id));
        row
    }
}

fn place(
    seeds: &[SeedStatus],
    check: &ReviewedOriginal,
) -> std::result::Result<(Place, String), String> {
    let hold = |reason: &str| Err(reason.to_owned());
    let place = match seeds.first() {
        None if check.linked && !check.released => {
            return hold("Shares its data with a file that no connected client reports.")
        }
        None => Place::Alone,
        Some(first) => {
            if seeds.iter().any(|s| s.info_hash != first.info_hash) {
                return hold("More than one torrent uses this file.");
            }
            if let Some(reason) = seeds.iter().find_map(|s| s.storage_hold(true)) {
                return hold(reason);
            }
            if !check.linked {
                return hold("The torrent seeds straight from the library folder.");
            }
            Place::Torrent(first.info_hash.clone())
        }
    };
    Ok((place, check.fingerprint.clone()))
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
struct Step {
    id: String,
    keep: String,
    name: String,
    fingerprint: String,
    same_resolution: bool,
    #[serde(skip)]
    bytes: u64,
    #[serde(skip)]
    subtitles: usize,
}

/// Standalone files first. Then one torrent at a time, so stopping early
/// leaves later torrents seeding.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
struct Plan(Vec<(Option<String>, Vec<Step>)>);

impl Plan {
    fn new<'a>(rows: impl Iterator<Item = &'a Row<'a>>) -> Self {
        let mut groups = BTreeMap::<Option<String>, Vec<Step>>::new();
        for row in rows {
            let Ok((place, fingerprint)) = &row.outcome else {
                continue;
            };
            let hash = match place {
                Place::Alone => None,
                Place::Torrent(hash) => Some(hash.clone()),
            };
            let episode = row.file.episode.as_deref().unwrap_or_default();
            groups.entry(hash).or_default().push(Step {
                id: row.file.id.clone(),
                keep: row.keep.id.clone(),
                name: format!("{} {episode}", row.file.title).trim().to_owned(),
                fingerprint: fingerprint.clone(),
                same_resolution: row.same_resolution,
                bytes: row.file.bytes,
                subtitles: row.subtitles.len(),
            });
        }
        for steps in groups.values_mut() {
            steps.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
        }
        Self(groups.into_iter().collect())
    }

    fn steps(&self) -> impl Iterator<Item = &Step> {
        self.0.iter().flat_map(|(_, steps)| steps)
    }

    fn digest(&self, policy: &StoragePolicy, issued: DateTime<Utc>, releases: &[Value]) -> String {
        compute_policy_digest(
            &json!(["library.cleanup.v2", issued, policy, self, releases]).to_string(),
            None,
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
struct ProblemGroup {
    reason: String,
    count: usize,
    files: Vec<String>,
    truncated: usize,
}

#[derive(Clone, Debug, Default, serde::Serialize)]
struct Progress {
    /// The slot remains occupied until the owner publishes its final snapshot.
    #[serde(skip)]
    stop: Option<CancellationToken>,
    /// `running`, `waiting` for playback, `stopping`, `blocked`, `stopped` or `done`.
    state: &'static str,
    stage: &'static str,
    workers: usize,
    files: usize,
    bytes: u64,
    verified_bytes: u64,
    deleted: usize,
    freed_bytes: u64,
    kept: usize,
    uncertain: usize,
    torrents_stopped: usize,
    current: String,
    current_files: Vec<String>,
    problems: Vec<Value>,
    problem_groups: Vec<ProblemGroup>,
    fleet_blocker: Option<FleetPayloadBlocker>,
    started_at: Option<DateTime<Utc>>,
    finished_at: Option<DateTime<Utc>>,
}

impl Progress {
    fn active(&self) -> bool {
        self.stop.is_some()
    }

    fn sync_current(&mut self) {
        self.current = self.current_files.first().cloned().unwrap_or_default();
    }

    fn problem(&mut self, name: &str, files: usize, reason: &str) {
        self.kept += files;
        if self.problems.len() < MAX_PROBLEMS {
            self.problems
                .push(json!({"name":name,"files":files,"reason":reason}));
        }
        let group = match self.problem_groups.iter_mut().find(|g| g.reason == reason) {
            Some(existing) => existing,
            None => {
                self.problem_groups.push(ProblemGroup {
                    reason: reason.to_owned(),
                    count: 0,
                    files: Vec::new(),
                    truncated: 0,
                });
                self.problem_groups.last_mut().unwrap()
            }
        };
        group.count += files;
        if !name.is_empty() {
            if group.files.len() < MAX_FILES_PER_GROUP {
                if files > 1 {
                    group.files.push(format!("{name} ({files} files)"));
                } else {
                    group.files.push(name.to_owned());
                }
            } else {
                group.truncated += files;
            }
        }
        self.problem_groups
            .sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.reason.cmp(&b.reason)));
    }
}

/// In memory on purpose. After a restart the remaining files are simply still
/// listed, and deleting them takes a new review.
#[derive(Clone, Default)]
pub(in crate::runtime) struct Job {
    progress: Arc<Mutex<Progress>>,
    reconciling: Arc<tokio::sync::Mutex<()>>,
    last_check: Arc<Mutex<Value>>,
}

impl Job {
    fn update<T>(&self, f: impl FnOnce(&mut Progress) -> T) -> T {
        f(&mut self.progress.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn snapshot(&self) -> Value {
        self.update(|p| {
            if p.state.is_empty() {
                Value::Null
            } else {
                let mut val = json!(p);
                // The historical freed_bytes field sums removed file sizes.
                val["logical_removed_bytes"] = json!(p.freed_bytes);
                val["physical_reclaimed_bytes"] = Value::Null;
                let elapsed_secs = p
                    .started_at
                    .map(|start| {
                        let end = p.finished_at.unwrap_or_else(Utc::now);
                        (end - start).num_seconds().max(0) as u64
                    })
                    .unwrap_or(0);
                let settled = p.deleted + p.kept;
                let eta_secs = if p.active() && settled >= 2 && elapsed_secs >= 1 {
                    let remaining = p.files.saturating_sub(settled);
                    if remaining == 0 {
                        Some(0u64)
                    } else if p.verified_bytes > 0 && p.bytes > p.verified_bytes {
                        Some(
                            ((elapsed_secs as u128)
                                .saturating_mul((p.bytes - p.verified_bytes) as u128)
                                / p.verified_bytes as u128) as u64,
                        )
                    } else {
                        Some(
                            ((elapsed_secs as u128).saturating_mul(remaining as u128)
                                / settled as u128) as u64,
                        )
                    }
                } else {
                    None
                };
                val["elapsed_secs"] = json!(elapsed_secs);
                val["eta_secs"] = json!(eta_secs);
                val
            }
        })
    }

    // Claim the single slot before anything is stopped or deleted.
    fn begin(&self, plan: &Plan, parent: &CancellationToken) -> Option<Slot> {
        let _admission = self.reconciling.try_lock().ok()?;
        self.update(|p| {
            if p.active() {
                return None;
            }
            let stop = parent.child_token();
            *p = Progress {
                stop: Some(stop.clone()),
                state: "running",
                stage: "verifying",
                workers: 1,
                files: plan.steps().count(),
                bytes: plan.steps().map(|s| s.bytes).sum(),
                started_at: Some(Utc::now()),
                ..Default::default()
            };
            Some(Slot {
                job: self.clone(),
                stop,
                finished: false,
            })
        })
    }

    fn interrupted(&self) {
        self.update(|p| {
            p.uncertain += 1;
            if let Some(stop) = &p.stop {
                p.state = "stopping";
                p.stage = "stopping";
                stop.cancel();
            }
        });
    }

    fn request_stop(&self, blocker: Option<FleetPayloadBlocker>) {
        self.update(|p| {
            if let Some(stop) = &p.stop {
                if p.fleet_blocker.is_none() {
                    p.fleet_blocker = blocker;
                }
                // Keep polling while other workers finish their current effects.
                p.state = "stopping";
                p.stage = "stopping";
                stop.cancel();
            }
        });
    }

    fn dismiss(&self) -> Result<()> {
        self.update(|p| {
            if p.active() {
                return Err(MonarrError::Policy(
                    "Cannot dismiss a running cleanup job.".into(),
                ));
            }
            *p = Progress::default();
            Ok(())
        })
    }
}

/// Owned from admission through worker drain, even if the task is never polled.
struct Slot {
    job: Job,
    stop: CancellationToken,
    finished: bool,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.job.update(|p| {
            p.state = if p.fleet_blocker.is_some() {
                "blocked"
            } else if self.finished && !self.stop.is_cancelled() {
                "done"
            } else {
                "stopped"
            };
            p.stage = p.state;
            p.current_files.clear();
            p.current.clear();
            p.finished_at = Some(Utc::now());
            p.stop = None;
        });
    }
}

struct ActiveFileGuard {
    job: Job,
    name: String,
}

impl ActiveFileGuard {
    fn enter(job: &Job, name: &str, stage: &'static str) -> Option<Self> {
        job.update(|p| {
            // Stop and admission must agree on which files are already in progress.
            if p.stop.as_ref().is_none_or(CancellationToken::is_cancelled) {
                return None;
            }
            if p.state == "running" {
                p.stage = stage;
            }
            p.current_files.push(name.to_owned());
            p.sync_current();
            Some(Self {
                job: job.clone(),
                name: name.to_owned(),
            })
        })
    }
}

impl Drop for ActiveFileGuard {
    fn drop(&mut self) {
        self.job.update(|p| {
            if let Some(pos) = p.current_files.iter().position(|n| n == &self.name) {
                p.current_files.remove(pos);
            }
            p.sync_current();
        });
    }
}

enum StepError {
    FleetBlocker(Box<FleetPayloadBlocker>),
    FileKept(String),
    OutcomeUnknown,
}

/// The two destructive effects, and the reasons to pause or end a run.
trait Effects: Send + Sync {
    fn playing(&self) -> bool;
    fn unchanged(&self) -> impl std::future::Future<Output = bool> + Send;
    fn release(
        &self,
        hash: &str,
        steps: &[Step],
    ) -> impl std::future::Future<Output = Result<()>> + Send;
    fn delete(
        &self,
        step: &Step,
    ) -> impl std::future::Future<Output = std::result::Result<u64, StepError>> + Send;
}

struct Live {
    guardian: GuardianEngine,
    session: CleanupSession,
    policy: StoragePolicy,
    probe: std::path::PathBuf,
}

impl Effects for Live {
    fn playing(&self) -> bool {
        self.guardian.playback_hold().is_none_or(|check| check())
    }

    async fn unchanged(&self) -> bool {
        self.guardian.storage_recycling_allowed(&self.policy)
            && self
                .guardian
                .saved_storage_policy()
                .await
                .is_ok_and(|p| p == self.policy)
    }

    async fn release(&self, hash: &str, steps: &[Step]) -> Result<()> {
        let files: Vec<_> = steps
            .iter()
            .map(|s| {
                (
                    s.id.clone(),
                    s.keep.clone(),
                    s.fingerprint.clone(),
                    s.same_resolution,
                )
            })
            .collect();
        let res = self
            .guardian
            .release_reviewed_mixed(&self.policy, hash, &files)
            .await;
        self.session.invalidate_fleet().await;
        res
    }

    async fn delete(&self, step: &Step) -> std::result::Result<u64, StepError> {
        self.guardian
            .delete_reviewed_mixed_with_session(
                &self.session,
                &self.policy,
                &step.id,
                &step.keep,
                &self.probe,
                &step.fingerprint,
                step.same_resolution,
            )
            .await
            .map_err(|err| match err {
                ReviewedDeleteError::FleetBlocker(b) => StepError::FleetBlocker(b),
                ReviewedDeleteError::Held(e) => StepError::FileKept(explain(&e)),
                ReviewedDeleteError::OutcomeUnknown => StepError::OutcomeUnknown,
            })
    }
}

fn explain(e: &MonarrError) -> String {
    match e {
        MonarrError::Policy(reason) => reason.clone(),
        other => monarr_core::redact_embedded_urls(&other.to_string()),
    }
}

// Playback pauses a run, it does not end one. False means stop.
async fn proceed(fx: &impl Effects, job: &Job, stop: &CancellationToken, poll: Duration) -> bool {
    while !stop.is_cancelled() && fx.playing() {
        job.update(|p| {
            if p.state == "running" {
                p.state = "waiting";
                p.stage = "waiting_playback";
            }
        });
        tokio::select! {
            _ = stop.cancelled() => {}
            _ = tokio::time::sleep(poll) => {}
        }
    }
    job.update(|p| {
        if p.state == "waiting" {
            p.state = "running";
            p.stage = "verifying";
        }
    });
    if stop.is_cancelled() {
        return false;
    }
    if !fx.unchanged().await {
        job.update(|p| {
            if p.fleet_blocker.is_none() {
                p.problems.push(json!({"name":"","files":0,
                    "reason":"Stopped because the storage or Guardian settings changed."}));
            }
        });
        return false;
    }
    !stop.is_cancelled()
}

#[cfg(test)]
async fn run(fx: impl Effects, plan: Plan, slot: Slot, poll: Duration) {
    run_with_concurrency(fx, plan, slot, poll, 1).await;
}

async fn run_with_concurrency(
    fx: impl Effects,
    plan: Plan,
    mut slot: Slot,
    poll: Duration,
    concurrency: usize,
) {
    let workers = concurrency.max(1);
    let job = &slot.job;
    let stop = &slot.stop;
    job.update(|p| p.workers = workers);
    let finished = 'all: {
        for (hash, steps) in &plan.0 {
            if let Some(hash) = hash {
                if !proceed(&fx, job, stop, poll).await {
                    break 'all false;
                }
                let name = steps.first().map(|s| s.name.as_str()).unwrap_or_default();
                let Some(guard) = ActiveFileGuard::enter(job, name, "releasing") else {
                    break 'all false;
                };
                let res = fx.release(hash, steps).await;
                drop(guard);
                if let Err(e) = res {
                    // A lost reply can hide a removal, so claim only the files.
                    let reason =
                        format!("Its torrent could not be stopped safely. {}", explain(&e));
                    job.update(|p| p.problem(name, steps.len(), &reason));
                    continue;
                }
                job.update(|p| p.torrents_stopped += 1);
            }
            if workers <= 1 {
                for step in steps {
                    if !proceed(&fx, job, stop, poll).await {
                        break 'all false;
                    }
                    let Some(guard) = ActiveFileGuard::enter(job, &step.name, "verifying") else {
                        break 'all false;
                    };
                    let res = fx.delete(step).await;
                    drop(guard);
                    match res {
                        Ok(bytes) => job.update(|p| {
                            p.deleted += 1;
                            p.freed_bytes = p.freed_bytes.saturating_add(bytes);
                            p.verified_bytes = p.verified_bytes.saturating_add(step.bytes);
                        }),
                        Err(StepError::FileKept(reason)) => job.update(|p| {
                            p.verified_bytes = p.verified_bytes.saturating_add(step.bytes);
                            p.problem(&step.name, 1, &reason);
                        }),
                        Err(StepError::OutcomeUnknown) => {
                            job.interrupted();
                            break 'all false;
                        }
                        Err(StepError::FleetBlocker(blocker)) => {
                            job.request_stop(Some(*blocker));
                            break 'all false;
                        }
                    }
                }
            } else {
                let aborted = std::sync::atomic::AtomicBool::new(false);
                futures::stream::iter(steps)
                    .for_each_concurrent(workers, |step| {
                        let fx = &fx;
                        let aborted = &aborted;
                        async move {
                            if stop.is_cancelled()
                                || aborted.load(std::sync::atomic::Ordering::Acquire)
                            {
                                aborted.store(true, std::sync::atomic::Ordering::Release);
                                return;
                            }
                            if !proceed(fx, job, stop, poll).await {
                                aborted.store(true, std::sync::atomic::Ordering::Release);
                                return;
                            }
                            let Some(guard) = ActiveFileGuard::enter(job, &step.name, "verifying")
                            else {
                                aborted.store(true, std::sync::atomic::Ordering::Release);
                                return;
                            };
                            let res = fx.delete(step).await;
                            drop(guard);
                            match res {
                                Ok(bytes) => job.update(|p| {
                                    p.deleted += 1;
                                    p.freed_bytes = p.freed_bytes.saturating_add(bytes);
                                    p.verified_bytes = p.verified_bytes.saturating_add(step.bytes);
                                }),
                                Err(StepError::FileKept(reason)) => job.update(|p| {
                                    p.verified_bytes = p.verified_bytes.saturating_add(step.bytes);
                                    p.problem(&step.name, 1, &reason);
                                }),
                                Err(StepError::OutcomeUnknown) => {
                                    job.interrupted();
                                    aborted.store(true, std::sync::atomic::Ordering::Release);
                                }
                                Err(StepError::FleetBlocker(blocker)) => {
                                    job.request_stop(Some(*blocker));
                                    aborted.store(true, std::sync::atomic::Ordering::Release);
                                }
                            }
                        }
                    })
                    .await;
                if aborted.load(std::sync::atomic::Ordering::Acquire) || stop.is_cancelled() {
                    break 'all false;
                }
            }
        }
        true
    };
    slot.finished = finished;
}

impl MonarrRuntime {
    async fn cleanup_rows<'a>(
        &self,
        policy: &StoragePolicy,
        videos: &'a [Video],
        inventory: &SeedInventory,
        hold: Option<&str>,
        only: Option<&HashSet<&str>>,
    ) -> Result<Vec<Row<'a>>> {
        let target = policy.target_resolution;
        let verified = self.db.verified_episode_preferences(None).await?;
        let preferences = snapshot_preferences(videos, &verified);
        let by_id: HashMap<_, _> = videos.iter().map(|f| (f.id.as_str(), f)).collect();
        let mut found: Vec<_> = videos
            .iter()
            .filter(|f| !f.superseded && f.px > target.px())
            .filter(|f| only.is_none_or(|ids| ids.contains(f.id.as_str())))
            .filter_map(|f| Some((f, *by_id.get(f.replacement.as_deref()?)?)))
            .map(|(f, keep)| {
                let chosen = f.node.as_deref().and_then(|n| preferences.get(n));
                (f, keep, chosen == Some(&keep.id.as_str()), false)
            })
            .collect();
        let mut seen_ids: HashSet<&str> = found.iter().map(|(f, ..)| f.id.as_str()).collect();
        type SameResKey<'a> = (&'a str, Option<&'a str>, Option<&'a str>);
        let mut same_res_groups: BTreeMap<SameResKey<'_>, Vec<&Video>> = BTreeMap::new();
        for f in videos.iter().filter(|f| {
            !f.superseded
                && f.recovery_at.is_none()
                && f.kind == MediaKind::Tv
                && f.exact
                && f.counted
                && f.bytes > 0
        }) {
            same_res_groups
                .entry((f.item.as_str(), f.edition.as_deref(), f.node.as_deref()))
                .or_default()
                .push(f);
        }
        for group in same_res_groups.into_values() {
            let [a, b] = group.as_slice() else {
                continue;
            };
            if a.px == 0
                || a.px != b.px
                || a.edition.is_some()
                || b.edition.is_some()
                || a.episode.as_deref().is_some_and(|e| e.starts_with("S00"))
            {
                continue;
            }
            // Always keep the smaller file. For identical byte sizes, keep the
            // seeded copy, then the active episode pointer, then smaller ID.
            let (old, keep) = if a.bytes > b.bytes {
                (*a, *b)
            } else if b.bytes > a.bytes {
                (*b, *a)
            } else {
                let a_seeded = !a.seeds(inventory).is_empty();
                let b_seeded = !b.seeds(inventory).is_empty();
                if a_seeded && !b_seeded {
                    (*b, *a)
                } else if b_seeded && !a_seeded {
                    (*a, *b)
                } else if a.episode_reference && !b.episode_reference {
                    (*b, *a)
                } else if b.episode_reference && !a.episode_reference {
                    (*a, *b)
                } else if a.id <= b.id {
                    (*b, *a)
                } else {
                    (*a, *b)
                }
            };
            if only.is_some_and(|ids| !ids.contains(old.id.as_str()))
                || !seen_ids.insert(old.id.as_str())
            {
                continue;
            }
            found.push((old, keep, true, true));
        }
        let pairs = found
            .iter()
            .filter(|(_, _, verified, _)| *verified)
            .map(|(f, keep, _, same_resolution)| ReviewedRequest {
                old: f.id.clone(),
                keep: keep.id.clone(),
                same_resolution: *same_resolution,
            })
            .collect();
        let single_qbit_only = self.transfers.qbit_backends().await.len() == 1
            && self.transfers.bt_backends().await.len() == 1;
        let mut checks = self
            .guardian
            .reviewed_originals_mixed(pairs)
            .await?
            .into_iter();
        Ok(found
            .into_iter()
            .map(|(file, keep, verified, same_resolution)| {
                let seeds = file.seeds(inventory);
                let mut subtitles = Vec::new();
                let outcome = if file.kind != MediaKind::Tv {
                    Err("Movies are compared one at a time. Use Review duplicates.".to_owned())
                } else if !verified {
                    Err(format!("The {}p copy is not verified yet.", target.px()))
                } else {
                    match checks.next() {
                        Some(Ok(check)) => {
                            let outcome = match hold {
                                Some(reason) => Err(reason.to_owned()),
                                None => match place(&seeds, &check) {
                                    Ok((Place::Torrent(_), _)) if !single_qbit_only => Err(
                                        "Stopping a seeding torrent requires a single connected qBittorrent client."
                                            .to_owned(),
                                    ),
                                    other => other,
                                },
                            };
                            subtitles = check.subtitles;
                            outcome
                        }
                        Some(Err(reason)) => Err(reason.into_owned()),
                        None => Err("This file could not be checked.".to_owned()),
                    }
                };
                Row {
                    file,
                    keep,
                    seeds,
                    verified,
                    same_resolution,
                    subtitles,
                    outcome,
                }
            })
            .collect())
    }

    // Without a complete view of connected BitTorrent clients, a seeding file looks unused.
    async fn cleanup_seeds(&self, policy: &StoragePolicy) -> (SeedInventory, Option<&'static str>) {
        if let Some(hold) = self.library_hold(MediaKind::Tv, policy).await {
            return (SeedInventory::default(), Some(hold));
        }
        match self.guardian.storage_seed_inventory(policy).await {
            Ok(seeds) => (seeds, None),
            Err(_) => (
                SeedInventory::default(),
                Some("The torrent list is unavailable, so seeding files can’t be ruled out."),
            ),
        }
    }

    async fn preflight_blocker(&self, hold: Option<&str>) -> Option<FleetPayloadBlocker> {
        if hold.is_some() || self.transfers.bt_backends().await.is_empty() {
            return None;
        }
        self.guardian.preflight_cleanup_fleet().await.ok().flatten()
    }

    /// A read-only list never mutates the catalog. Recovery holds admission
    /// separately so ordinary in-flight intents cannot be classified as crashes.
    pub(crate) async fn reconcile_interrupted_cleanup(&self) -> Result<Value> {
        self.gate(ModuleId::Guardian)?;
        self.gate_media_kind(Some(MediaKind::Tv))?;
        self.ensure_mutations_allowed_for_kind(MediaKind::Tv, "library_storage")
            .await?;
        let job = &self.library_cleanup;
        let _admission = job.reconciling.try_lock().map_err(|_| {
            MonarrError::Policy(
                "A file check is already running. Refresh the list in a moment.".into(),
            )
        })?;
        if job.update(|p| p.active()) {
            return Err(MonarrError::Policy(
                "Wait for cleanup to finish before checking files.".into(),
            ));
        }
        let mut report = self.guardian.reconcile_reviewed_cleanup().await?;
        if report["repaired"] != 0 || report["retained"] != 0 || report["uncertain"] != 0 {
            report["checked_at"] = json!(Utc::now());
            *job.last_check
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = report.clone();
        }
        if let Some(fields) = report.as_object_mut() {
            fields.remove("checks");
        }
        report["job"] = job.snapshot();
        Ok(report)
    }

    fn cleanup_snapshot(&self) -> Value {
        let mut job = self.library_cleanup.snapshot();
        if job["stage"] != "waiting_playback" {
            return job;
        }
        // Read the nonblocking observers only. Unknown is distinct from idle.
        #[cfg(feature = "mediaserver")]
        {
            let (direct, stream) = self.mediaserver.retention_counts();
            job["monarr_readers"] = json!(direct);
            job["monarr_streams"] = json!(stream);
        }
        #[cfg(feature = "plex")]
        if self.gate(ModuleId::Plex).is_ok() {
            match self.plex.retention_viewers() {
                Some((count, viewers)) => {
                    job["plex_sessions"] = json!(count);
                    job["plex_viewers"] = json!(viewers
                        .into_iter()
                        .map(|(user, paused)| json!({"user":user,"paused":paused}))
                        .collect::<Vec<_>>());
                }
                None => job["plex_unavailable"] = json!(true),
            }
        } else if self
            .config
            .try_read()
            .map_or(true, |c| c.effective_plex_config().enabled)
        {
            job["plex_unavailable"] = json!(true);
        }
        job
    }

    async fn cleanup_report(&self, policy: &StoragePolicy) -> Result<Value> {
        let mut interrupted = if self.library_cleanup.update(|p| p.active()) {
            Vec::new()
        } else {
            self.guardian.interrupted_cleanup_files().await?
        };
        // Bind advice to the exact attempt. Reusing a file ID after another
        // review must never bring back an earlier playback or storage warning.
        let mut last_check = self
            .library_cleanup
            .last_check
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let checks = last_check.as_object_mut().and_then(|v| v.remove("checks"));
        for row in &mut interrupted {
            let operation = row.as_object_mut().and_then(|r| r.remove("operation"));
            if let Some(reason) = operation
                .as_ref()
                .and_then(Value::as_str)
                .and_then(|id| checks.as_ref()?.get(id))
            {
                row["check"] = reason.clone();
            }
        }
        // An unidentified survivor could be any of the candidates. Skip the
        // catalog and client scans and show the single database warning.
        if interrupted.iter().any(|r| r["unreadable"] == true) {
            return Ok(json!({
                "target_resolution":policy.target_resolution,
                "interrupted":interrupted, "last_check":last_check, "job":self.cleanup_snapshot(),
                "files":[], "torrents":[], "hold":null, "available_bytes":null, "fleet_blocker":null
            }));
        }
        let videos = self
            .video_inventory(Inventory::Full, policy.target_resolution)
            .await?;
        let (seeds, hold) = self.cleanup_seeds(policy).await;
        let fleet_blocker = self.preflight_blocker(hold).await;
        let mut rows = self
            .cleanup_rows(policy, &videos, &seeds, hold, None)
            .await?;
        // Neither side of an unconfirmed pair belongs in the ordinary list.
        let pending: HashSet<_> = interrupted
            .iter()
            .flat_map(|r| [r["id"].as_str(), r["keep_id"].as_str()])
            .flatten()
            .collect();
        rows.retain(|r| {
            !pending.contains(r.file.id.as_str()) && !pending.contains(r.keep.id.as_str())
        });
        let used: HashSet<_> = rows
            .iter()
            .flat_map(|r| r.seeds.iter().map(|s| s.transfer_id))
            .collect();
        let torrents: Vec<_> = seeds
            .all()
            .iter()
            .filter(|s| used.contains(&s.transfer_id))
            .collect();
        let (free, _) = Self::observed_library_space(&videos).await;
        Ok(
            json!({"target_resolution":policy.target_resolution,"hold":hold,"available_bytes":free,
                "interrupted":interrupted,
                "last_check":last_check,
                "fleet_blocker":fleet_blocker,
                "files":rows.iter().map(Row::describe).collect::<Vec<_>>(),
                "torrents":torrents,"job":self.cleanup_snapshot()}),
        )
    }

    /// Selected files that can go right now, and why the others cannot. A
    /// torrent that Guardian would refuse to stop holds all of its files.
    async fn cleanup_plan(
        &self,
        policy: &StoragePolicy,
        ids: &[String],
        for_review: bool,
    ) -> Result<(Plan, Value, Vec<Value>)> {
        let selected: HashSet<_> = ids.iter().map(String::as_str).collect();
        if selected.is_empty() || selected.len() > MAX_FILES {
            return Err(MonarrError::Parse(format!(
                "Select between 1 and {MAX_FILES} files."
            )));
        }
        let videos = self
            .video_inventory(Inventory::Full, policy.target_resolution)
            .await?;
        let (seeds, hold) = self.cleanup_seeds(policy).await;
        let mut rows = self
            .cleanup_rows(policy, &videos, &seeds, hold, Some(&selected))
            .await?;
        let hashes: BTreeSet<_> = rows
            .iter()
            .filter_map(|r| match &r.outcome {
                Ok((Place::Torrent(hash), _)) => Some(hash.clone()),
                _ => None,
            })
            .collect();
        let refused: HashSet<String> = futures::stream::iter(hashes)
            .map(|hash| async move {
                let allowed = self.guardian.release_allowed(policy, &hash).await;
                (!allowed).then_some(hash)
            })
            .buffer_unordered(4)
            .filter_map(|hash| async move { hash })
            .collect()
            .await;
        for row in &mut rows {
            if matches!(&row.outcome, Ok((Place::Torrent(hash), _)) if refused.contains(hash)) {
                row.outcome = Err("Guardian would not let this torrent be stopped.".into());
            }
        }
        let plan = Plan::new(rows.iter());
        let going: HashSet<_> = plan.steps().map(|s| s.id.as_str()).collect();
        // Inventory the other episodes once. Consent to stop a torrent covers
        // the affected client and files, never transient ratios or seed times.
        let stopping: HashSet<&str> = plan.0.iter().filter_map(|(h, _)| h.as_deref()).collect();
        let mut companions = BTreeMap::<String, BTreeMap<&str, &Video>>::new();
        if !stopping.is_empty() {
            for video in videos
                .iter()
                .filter(|f| !f.superseded && !going.contains(f.id.as_str()))
            {
                for seed in video.seeds(&seeds) {
                    if stopping.contains(seed.info_hash.as_str()) {
                        companions
                            .entry(seed.info_hash)
                            .or_default()
                            .insert(video.id.as_str(), video);
                    }
                }
            }
        }
        let mut releases = Vec::new();
        let torrents: Vec<_> = plan
            .0
            .iter()
            .filter_map(|(hash, steps)| {
                let hash = hash.as_deref()?;
                let status = seeds.by_hash(hash);
                let clients:BTreeSet<_>=status.iter().map(|s|(&s.instance_id,&s.name,&s.tracker_domain)).collect();
                let retained=companions.remove(hash).unwrap_or_default();
                let staying: Vec<_> = retained.values()
                    .map(|f| json!({"title":f.title,"episode":f.episode,"resolution":resolution(f.px),"bytes":f.bytes}))
                    .collect();
                let identities:Vec<_>=retained.iter().map(|(id,f)|(id,f.inode)).collect();
                releases.push(json!([hash,clients,identities,staying]));
                Some(json!({"seed":status.first(),"files":steps.len(),
                    "bytes":steps.iter().map(|s| s.bytes).sum::<u64>(),"staying":staying}))
            })
            .collect();
        let known: HashSet<_> = rows.iter().map(|r| r.file.id.as_str()).collect();
        let mut skipped: Vec<_> = rows
            .iter()
            .filter_map(|r| {
                let mut row = r.label();
                row["reason"] = json!(r.outcome.as_ref().err()?);
                Some(row)
            })
            .collect();
        skipped.extend(
            selected
                .iter()
                .filter(|id| !known.contains(*id))
                .map(|id| json!({"id":id,"title":"","reason":"No longer in this list."})),
        );
        let fleet_blocker = self.preflight_blocker(hold).await;
        let same_resolution_files = plan.steps().filter(|s| s.same_resolution).count();
        let mut summary = json!({"target_resolution":policy.target_resolution,
            "files":plan.steps().count(),"same_resolution_files":same_resolution_files,
            "bytes":plan.steps().map(|s| s.bytes).sum::<u64>(),
            "subtitles":plan.steps().map(|s| s.subtitles).sum::<usize>(),
            "torrents":torrents,"skipped":skipped,"fleet_blocker":fleet_blocker});
        // Only an actionable review needs paths. Build them from the very rows
        // used by Plan::new, without adding paths to receipts or job progress.
        if for_review && fleet_blocker.is_none() && !going.is_empty() {
            summary["reviewed_files"] =
                Value::Array(rows.iter().filter_map(Row::reviewed_file).collect());
        }
        Ok((plan, summary, releases))
    }

    pub(in crate::runtime) async fn cleanup_verified(
        &self,
        principal: &str,
        request: Option<Value>,
    ) -> Result<Value> {
        let request = request
            .map(serde_json::from_value::<Request>)
            .transpose()
            .map_err(|_| {
                MonarrError::Parse(
                    "Expected a review, confirmed deletion, file check, status check, stop or dismiss."
                        .into(),
                )
            })?;
        let store = &self.transfers.review_store;
        match request {
            None => {
                self.cleanup_report(&StoragePolicy::load(&self.db).await?)
                    .await
            }
            Some(Request::Reconcile) => self.reconcile_interrupted_cleanup().await,
            Some(Request::Status) => Ok(json!({"job":self.cleanup_snapshot()})),
            Some(Request::Stop) => {
                self.library_cleanup.request_stop(None);
                Ok(json!({"job":self.cleanup_snapshot()}))
            }
            Some(Request::Dismiss) => {
                self.library_cleanup.dismiss()?;
                Ok(json!({"job":self.cleanup_snapshot()}))
            }
            Some(Request::Review { file_ids }) => {
                let policy = StoragePolicy::load(&self.db).await?;
                let (plan, mut summary, releases) =
                    self.cleanup_plan(&policy, &file_ids, true).await?;
                if plan.steps().next().is_some() && summary["fleet_blocker"].is_null() {
                    let now = Utc::now();
                    let receipt = BatchReviewReceipt::from_decisions_for_principal(
                        &plan.digest(&policy, now, &releases),
                        principal,
                        &[],
                        now,
                        900,
                    );
                    summary["review_digest"] =
                        json!(store.issue(SCOPE, principal, receipt, now).review_digest);
                }
                Ok(summary)
            }
            Some(Request::Delete {
                confirm_permanent: false,
                ..
            }) => Err(MonarrError::Parse(
                "Permanent deletion requires explicit confirmation.".into(),
            )),
            Some(Request::Delete {
                file_ids,
                review_digest,
                confirm_permanent: true,
            }) => {
                let policy = StoragePolicy::load(&self.db).await?;
                let reviewed =
                    store.peek_for_apply(SCOPE, principal, &review_digest, Utc::now())?;
                self.gate(ModuleId::Guardian)?;
                self.gate(ModuleId::BtExternal)?;
                self.gate_media_kind(Some(MediaKind::Tv))?;
                self.ensure_mutations_allowed_for_kind(MediaKind::Tv, "library_storage")
                    .await?;
                let (plan, summary, releases) =
                    self.cleanup_plan(&policy, &file_ids, false).await?;
                if !summary["fleet_blocker"].is_null() {
                    return Err(MonarrError::Policy(
                        "A torrent client needs attention. Review the files again.".into(),
                    ));
                }
                store.validate_and_consume(
                    SCOPE,
                    principal,
                    &review_digest,
                    &reviewed.policy_digest,
                    &[],
                    &plan.digest(&policy, reviewed.reviewed_at, &releases),
                    Utc::now(),
                )?;
                let job = self.library_cleanup.clone();
                let slot = job.begin(&plan, &self.core_cancel).ok_or_else(|| {
                    MonarrError::Policy("Another cleanup is still running.".into())
                })?;
                let live = Live {
                    guardian: self.guardian.clone(),
                    session: CleanupSession::default(),
                    policy,
                    probe: self.config.read().await.media.ffprobe_bin.clone().into(),
                };
                let report = json!({"job":job.snapshot()});
                let task = tokio::spawn(run_with_concurrency(
                    live,
                    plan,
                    slot,
                    Duration::from_secs(15),
                    STANDALONE_CONCURRENCY,
                ));
                self.register_core_task("library_cleanup", task).await;
                Ok(report)
            }
        }
    }
}

#[cfg(all(test, unix, feature = "media-tv"))]
mod tests;
