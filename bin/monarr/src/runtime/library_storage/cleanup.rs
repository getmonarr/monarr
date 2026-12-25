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
    ReviewedOriginal, StoragePolicy,
};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const SCOPE: ReviewScopeKind = ReviewScopeKind::LibraryCleanup;
const MAX_FILES: usize = 5_000;
const MAX_PROBLEMS: usize = 200;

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
    Stop,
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
    /// The original's own subtitle files, which go with it.
    subtitles: Vec<std::path::PathBuf>,
    outcome: std::result::Result<(Place, String), String>,
}

impl Row<'_> {
    fn label(&self) -> Value {
        json!({"id":self.file.id,"title":self.file.title,"episode":self.file.episode})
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

    fn digest(&self, policy: &StoragePolicy, issued: DateTime<Utc>) -> String {
        compute_policy_digest(
            &json!(["library.cleanup.v1", issued, policy, self]).to_string(),
            None,
        )
    }
}

#[derive(Clone, Debug, Default, serde::Serialize)]
struct Progress {
    /// `running`, `waiting` for playback, `stopping`, `stopped` or `done`.
    state: &'static str,
    files: usize,
    bytes: u64,
    deleted: usize,
    freed_bytes: u64,
    kept: usize,
    torrents_stopped: usize,
    current: String,
    problems: Vec<Value>,
    started_at: Option<DateTime<Utc>>,
    finished_at: Option<DateTime<Utc>>,
}

impl Progress {
    fn active(&self) -> bool {
        matches!(self.state, "running" | "waiting" | "stopping")
    }

    fn problem(&mut self, name: &str, files: usize, reason: &str) {
        self.kept += files;
        if self.problems.len() < MAX_PROBLEMS {
            self.problems
                .push(json!({"name":name,"files":files,"reason":reason}));
        }
    }
}

/// In memory on purpose. After a restart the remaining files are simply still
/// listed, and deleting them takes a new review.
#[derive(Clone, Default)]
pub(in crate::runtime) struct Job {
    progress: Arc<Mutex<Progress>>,
    stop: Arc<Mutex<CancellationToken>>,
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
                json!(p)
            }
        })
    }

    // Claim the single slot before anything is stopped or deleted.
    fn begin(&self, plan: &Plan, parent: &CancellationToken) -> Option<CancellationToken> {
        self.update(|p| {
            if p.active() {
                return None;
            }
            *p = Progress {
                state: "running",
                files: plan.steps().count(),
                bytes: plan.steps().map(|s| s.bytes).sum(),
                started_at: Some(Utc::now()),
                ..Default::default()
            };
            // Under the same lock, so a stop can never reach an older job.
            let token = parent.child_token();
            *self.stop.lock().unwrap_or_else(PoisonError::into_inner) = token.clone();
            Some(token)
        })
    }

    fn request_stop(&self) {
        self.update(|p| {
            if p.active() {
                p.state = "stopping";
                self.stop
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .cancel();
            }
        });
    }
}

/// Frees the slot however the run ends, a panic or shutdown included.
struct Slot(Job);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.update(|p| {
            if p.active() {
                p.state = "stopped";
            }
            p.current.clear();
            p.finished_at = Some(Utc::now());
        });
    }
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
    fn delete(&self, step: &Step) -> impl std::future::Future<Output = Result<u64>> + Send;
}

struct Live {
    guardian: GuardianEngine,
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
            .map(|s| (s.id.clone(), s.keep.clone(), s.fingerprint.clone()))
            .collect();
        self.guardian
            .release_reviewed(&self.policy, hash, &files)
            .await
    }

    async fn delete(&self, step: &Step) -> Result<u64> {
        self.guardian
            .delete_reviewed(
                &self.policy,
                &step.id,
                &step.keep,
                &self.probe,
                &step.fingerprint,
            )
            .await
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
        }
    });
    if stop.is_cancelled() {
        return false;
    }
    if !fx.unchanged().await {
        job.update(|p| {
            p.problems.push(json!({"name":"","files":0,
                "reason":"Stopped because the storage or Guardian settings changed."}));
        });
        return false;
    }
    true
}

async fn run(fx: impl Effects, plan: Plan, job: Job, stop: CancellationToken, poll: Duration) {
    let slot = Slot(job.clone());
    let finished = 'all: {
        for (hash, steps) in &plan.0 {
            if let Some(hash) = hash {
                if !proceed(&fx, &job, &stop, poll).await {
                    break 'all false;
                }
                let name = steps.first().map(|s| s.name.as_str()).unwrap_or_default();
                job.update(|p| p.current = name.to_owned());
                if let Err(e) = fx.release(hash, steps).await {
                    // A lost reply can hide a removal, so claim only the files.
                    let reason =
                        format!("Its torrent could not be stopped safely. {}", explain(&e));
                    job.update(|p| p.problem(name, steps.len(), &reason));
                    continue;
                }
                job.update(|p| p.torrents_stopped += 1);
            }
            for step in steps {
                if !proceed(&fx, &job, &stop, poll).await {
                    break 'all false;
                }
                job.update(|p| p.current = step.name.clone());
                match fx.delete(step).await {
                    Ok(bytes) => job.update(|p| {
                        p.deleted += 1;
                        p.freed_bytes = p.freed_bytes.saturating_add(bytes);
                    }),
                    Err(e) => job.update(|p| p.problem(&step.name, 1, &explain(&e))),
                }
            }
        }
        true
    };
    if finished {
        job.update(|p| p.state = "done");
    }
    drop(slot);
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
        let found: Vec<_> = videos
            .iter()
            .filter(|f| !f.superseded && f.px > target.px())
            .filter(|f| only.is_none_or(|ids| ids.contains(f.id.as_str())))
            .filter_map(|f| Some((f, *by_id.get(f.replacement.as_deref()?)?)))
            .map(|(f, keep)| {
                let chosen = f.node.as_deref().and_then(|n| preferences.get(n));
                (f, keep, chosen == Some(&keep.id.as_str()))
            })
            .collect();
        let pairs = found
            .iter()
            .filter(|(.., verified)| *verified)
            .map(|(f, keep, _)| (f.id.clone(), keep.id.clone()))
            .collect();
        let single_qbit_only = self.transfers.qbit_backends().await.len() == 1
            && self.transfers.bt_backends().await.len() == 1;
        let mut checks = self.guardian.reviewed_originals(pairs).await?.into_iter();
        Ok(found
            .into_iter()
            .map(|(file, keep, verified)| {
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

    async fn cleanup_report(&self, policy: &StoragePolicy) -> Result<Value> {
        let videos = self
            .video_inventory(Inventory::Full, policy.target_resolution)
            .await?;
        let (seeds, hold) = self.cleanup_seeds(policy).await;
        let rows = self
            .cleanup_rows(policy, &videos, &seeds, hold, None)
            .await?;
        let used: HashSet<_> = rows
            .iter()
            .flat_map(|r| r.seeds.iter().map(|s| s.transfer_id))
            .collect();
        let torrents: Vec<_> = seeds
            .all()
            .iter()
            .filter(|s| used.contains(&s.transfer_id))
            .collect();
        Ok(
            json!({"target_resolution":policy.target_resolution,"hold":hold,
                "files":rows.iter().map(Row::describe).collect::<Vec<_>>(),
                "torrents":torrents,"job":self.library_cleanup.snapshot()}),
        )
    }

    /// Selected files that can go right now, and why the others cannot. A
    /// torrent that Guardian would refuse to stop holds all of its files.
    async fn cleanup_plan(&self, policy: &StoragePolicy, ids: &[String]) -> Result<(Plan, Value)> {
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
        let torrents: Vec<_> = plan
            .0
            .iter()
            .filter_map(|(hash, steps)| {
                let hash = hash.as_deref()?;
                let status = seeds.by_hash(hash);
                let staying: Vec<_> = videos
                    .iter()
                    .filter(|f| !f.superseded && !going.contains(f.id.as_str()))
                    .filter(|f| f.seeds(&seeds).iter().any(|s| s.info_hash == hash))
                    .map(|f| json!({"title":f.title,"episode":f.episode,"resolution":resolution(f.px),"bytes":f.bytes}))
                    .collect();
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
        let summary = json!({"target_resolution":policy.target_resolution,
            "files":plan.steps().count(),"bytes":plan.steps().map(|s| s.bytes).sum::<u64>(),
            "subtitles":plan.steps().map(|s| s.subtitles).sum::<usize>(),
            "torrents":torrents,"skipped":skipped});
        Ok((plan, summary))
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
                    "Expected a review, a confirmed deletion, a status check or a stop.".into(),
                )
            })?;
        let policy = StoragePolicy::load(&self.db).await?;
        let store = &self.transfers.review_store;
        match request {
            None => self.cleanup_report(&policy).await,
            Some(Request::Status) => Ok(json!({"job":self.library_cleanup.snapshot()})),
            Some(Request::Stop) => {
                self.library_cleanup.request_stop();
                Ok(json!({"job":self.library_cleanup.snapshot()}))
            }
            Some(Request::Review { file_ids }) => {
                let (plan, mut summary) = self.cleanup_plan(&policy, &file_ids).await?;
                if plan.steps().next().is_some() {
                    let now = Utc::now();
                    let receipt = BatchReviewReceipt::from_decisions_for_principal(
                        &plan.digest(&policy, now),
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
                let reviewed =
                    store.peek_for_apply(SCOPE, principal, &review_digest, Utc::now())?;
                self.gate(ModuleId::Guardian)?;
                self.gate(ModuleId::BtExternal)?;
                self.gate_media_kind(Some(MediaKind::Tv))?;
                self.ensure_mutations_allowed_for_kind(MediaKind::Tv, "library_storage")
                    .await?;
                let (plan, _) = self.cleanup_plan(&policy, &file_ids).await?;
                store.validate_and_consume(
                    SCOPE,
                    principal,
                    &review_digest,
                    &reviewed.policy_digest,
                    &[],
                    &plan.digest(&policy, reviewed.reviewed_at),
                    Utc::now(),
                )?;
                let job = self.library_cleanup.clone();
                let stop = job.begin(&plan, &self.core_cancel).ok_or_else(|| {
                    MonarrError::Policy("Another cleanup is still running.".into())
                })?;
                let live = Live {
                    guardian: self.guardian.clone(),
                    policy,
                    probe: self.config.read().await.media.ffprobe_bin.clone().into(),
                };
                let report = json!({"job":job.snapshot()});
                let task = tokio::spawn(run(live, plan, job, stop, Duration::from_secs(15)));
                self.register_core_task("library_cleanup", task).await;
                Ok(report)
            }
        }
    }
}

#[cfg(all(test, unix, feature = "media-tv"))]
mod tests;
