//! One scan at a time. Persisted sharing rules and staged imports are the restart checkpoint.
use super::*;
use monarr_swarm::ingest::{backfill_eligible, IngestDisposition as D};
use monarr_swarm::{BackfillPolicy, MonarrSwarmBackend};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::Weak;
use tokio::sync::{mpsc, Mutex};
use tokio::time::Instant;

// Match the existing web confirmation window. The reviewer is local to
// the embedded owner and never enters a summary or a peer announcement.
const REVIEW_TTL: std::time::Duration = std::time::Duration::from_secs(300);
const SCHEDULED_SERVICE: &str = "monarr:library-backfill";

enum Origin {
    Manual {
        reviewer: SecretString,
        expires: Instant,
    },
    Scheduled,
}

struct Item {
    id: String,
    approved: ring::digest::Digest,
    length: u64,
}
pub(crate) struct Plan {
    id: String,
    policy: BackfillPolicy,
    files: VecDeque<Item>,
    owner: Weak<MonarrSwarmBackend>,
    origin: Origin,
}
impl Plan {
    fn approved_by(
        &self,
        actor: &str,
        body: &Value,
        policy: &BackfillPolicy,
        owner: &Arc<MonarrSwarmBackend>,
        now: Instant,
    ) -> bool {
        let Origin::Manual { reviewer, expires } = &self.origin else {
            return false;
        };
        now < *expires
            && reviewer.expose_secret() == actor
            && body["plan_id"] == self.id
            && self.policy == *policy
            && self.owner.ptr_eq(&Arc::downgrade(owner))
    }
}
#[derive(Default)]
struct State {
    preview: Option<Plan>,
    stop: Option<CancellationToken>,
    status: Value,
}
pub(crate) struct Backfill {
    state: Mutex<State>,
    tx: mpsc::Sender<Plan>,
    scanning: Mutex<()>,
    wake: tokio::sync::Notify,
    pub(super) interval: std::time::Duration,
}
fn refused(reason: &str) -> MonarrError {
    MonarrError::Policy(reason.into())
}
fn fingerprint(row: &Value) -> ring::digest::Digest {
    ring::digest::digest(&ring::digest::SHA256, row.to_string().as_bytes())
}
async fn key(db: &Database, vault: &SecretVault) -> Result<SecretString> {
    let blob = db
        .get_vault_secret_blob(NODE_KEY_VAULT_SLOT)
        .await?
        .ok_or_else(|| refused("Mycelium signing key required"))?;
    vault.open(NODE_KEY_VAULT_SLOT, &blob.ciphertext, &blob.nonce)
}
impl Backfill {
    pub(crate) fn new() -> (Arc<Self>, mpsc::Receiver<Plan>) {
        let (tx, rx) = mpsc::channel(1);
        (
            Arc::new(Self {
                state: Mutex::default(),
                tx,
                scanning: Mutex::default(),
                wake: Default::default(),
                interval: std::time::Duration::from_secs(300),
            }),
            rx,
        )
    }
    pub(crate) fn settings_changed(&self) {
        self.wake.notify_one();
    }
    pub(crate) async fn status(&self) -> Value {
        self.state.lock().await.status.clone()
    }
    pub(crate) async fn request(
        &self,
        swarm: &SwarmModule,
        db: &Database,
        vault: &SecretVault,
        actor: &str,
        body: &Value,
    ) -> Result<Value> {
        if actor.trim().is_empty() || actor.chars().any(char::is_control) {
            return Err(refused("Mycelium operator required"));
        }
        let dry = body["dry_run"] != false;
        if body["stop"] == true {
            let s = self.state.lock().await;
            let stop = s
                .stop
                .as_ref()
                .ok_or_else(|| refused("No active backfill"))?;
            if !dry {
                if s.status["plan_id"] != body["plan_id"] {
                    return Err(refused("Backfill changed"));
                }
                stop.cancel();
            }
            return Ok(s.status.clone());
        }
        let _scan = self
            .scanning
            .try_lock()
            .map_err(|_| refused("Backfill review in progress"))?;
        if self.tx.is_closed() {
            return Err(refused("Start the Mycelium daemon first"));
        }
        if self.state.lock().await.stop.is_some() {
            return Err(refused("Backfill already running"));
        }
        let policy = swarm.backfill_revision(&key(db, vault).await?).await?;
        if !dry {
            let owner = swarm
                .backend_if_open()
                .await
                .ok_or_else(|| refused("Mycelium is unavailable"))?;
            let mut s = self.state.lock().await;
            let plan = s
                .preview
                .as_ref()
                .filter(|p| p.approved_by(actor, body, &policy, &owner, Instant::now()))
                .ok_or_else(|| refused("Library review expired or sharing rules changed"))?;
            if plan.files.is_empty() {
                return Err(refused("No candidate files"));
            }
            let status = json!({"plan_id":plan.id,"state":"running","total":plan.files.len(),"published":0,"matched":0,"skipped":0,"failed":0});
            self.tx
                .try_send(s.preview.take().unwrap())
                .map_err(|_| refused("Backfill worker unavailable"))?;
            s.stop = Some(CancellationToken::new());
            s.status = status.clone();
            return Ok(status);
        }
        let (plan, summary) = Self::scan(swarm, db, policy, Some(actor)).await?;
        self.state.lock().await.preview = Some(plan);
        Ok(summary)
    }

    async fn scan(
        swarm: &SwarmModule,
        db: &Database,
        policy: BackfillPolicy,
        reviewer: Option<&str>,
    ) -> Result<(Plan, Value)> {
        let owner = swarm
            .backend_if_open()
            .await
            .ok_or_else(|| refused("Mycelium is unavailable"))?;
        let existing = swarm.seeded_imports().await?;
        let mut cursor = String::new();
        let mut files = VecDeque::new();
        let mut seasons = std::collections::HashSet::new();
        let (mut scanned, mut staged) = (0usize, 0usize);
        loop {
            let page = db.qbittorrent_import_page(cursor.clone()).await?;
            if page.is_empty() {
                break;
            }
            for row in page {
                scanned += 1;
                cursor = row["media_file_id"]
                    .as_str()
                    .ok_or_else(|| refused("Missing media file ID"))?
                    .to_owned();
                if row["media_kind"] == "tv" && row["exclusive"] == false {
                    if let Some(hash) = row["external_info_hash_v1"].as_str() {
                        if !seasons.insert(hash.to_ascii_lowercase()) {
                            continue;
                        }
                    }
                }
                let Some(row) = season::group(db, row).await? else {
                    continue;
                };
                if row["media_file_id"]
                    .as_str()
                    .is_some_and(|id| existing.contains(id))
                {
                    staged += 1;
                    continue;
                }
                if serde_json::from_value(row.clone())
                    .is_ok_and(|c| backfill_eligible(policy.rules(), &c))
                {
                    files.push_back(Item {
                        id: cursor.clone(),
                        approved: fingerprint(&row),
                        length: row["season_bytes"]
                            .as_u64()
                            .or_else(|| row["length_bytes"].as_u64())
                            .unwrap_or_default(),
                    });
                }
            }
        }
        let id = uuid::Uuid::new_v4().to_string();
        let summary = json!({"plan_id":id,"scanned":scanned,"existing":staged,"total":files.len(),"publish":policy.rules().auto_publish_enabled,"limit":policy.rules().effective_max_auto_publishes_per_hour()});
        let origin = match reviewer {
            Some(actor) => Origin::Manual {
                reviewer: SecretString::new(actor.to_owned()),
                expires: Instant::now() + REVIEW_TTL,
            },
            None => Origin::Scheduled,
        };
        Ok((
            Plan {
                id,
                policy,
                files,
                owner: Arc::downgrade(&owner),
                origin,
            },
            summary,
        ))
    }

    async fn automatic(
        &self,
        swarm: &SwarmModule,
        db: &Database,
        vault: &SecretVault,
    ) -> Result<Option<Plan>> {
        if !swarm.config().enabled {
            return Ok(None);
        }
        swarm.ensure_opened().await?;
        let policy = swarm.backfill_revision(&key(db, vault).await?).await?;
        if !policy.rules().auto_backfill_enabled {
            return Ok(None);
        }
        // Disabled checks must never contend with a manual review.
        let _scan = self.scanning.lock().await;
        if self.state.lock().await.stop.is_some() {
            return Ok(None);
        }
        let (plan, mut status) = Self::scan(swarm, db, policy, None).await?;
        let mut s = self.state.lock().await;
        s.preview = None;
        status["state"] = json!("running");
        status["automatic"] = json!(true);
        status["service"] = json!(SCHEDULED_SERVICE);
        status["policy_revision"] = json!(plan.policy.revision());
        status["schedule_id"] = json!(plan.policy.schedule_id());
        for k in ["published", "matched", "skipped", "failed"] {
            status[k] = json!(0);
        }
        s.status = status;
        s.stop = Some(CancellationToken::new());
        Ok(Some(plan))
    }

    pub(crate) async fn worker<F, Fut, G>(
        &self,
        mut rx: mpsc::Receiver<Plan>,
        swarm: Arc<SwarmModule>,
        db: Database,
        vault: SecretVault,
        cancel: CancellationToken,
        gate: F,
    ) where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = Result<G>>,
    {
        let mut next = tokio::time::Instant::now();
        loop {
            let selected = tokio::select! {
                biased;
                _ = cancel.cancelled() => return,
                p = rx.recv() => match p { Some(p) => Some(p), None => return },
                _ = self.wake.notified() => None,
                _ = tokio::time::sleep_until(next) => None,
            };
            let mut plan = if let Some(p) = selected {
                p
            } else {
                next = tokio::time::Instant::now() + self.interval;
                let Ok(_permit) = gate().await else { continue };
                let scan = tokio::select! {
                    _ = cancel.cancelled() => return,
                    result = self.automatic(&swarm,&db,&vault) => result,
                };
                match scan {
                    Ok(Some(p)) => p,
                    Ok(None) => continue,
                    Err(_) => {
                        debug!("Mycelium library scan deferred until the next check");
                        continue;
                    }
                }
            };
            // Preserve the existing scheduling and publication limits for
            // every scan, including manual reviews under a recurring policy.
            let rules = plan.policy.rules();
            let automatic = rules.auto_backfill_enabled;
            let stop = self.state.lock().await.stop.clone().expect("accepted job");
            let mut deferred = VecDeque::new();
            let result: Result<&str> = async {
                let limit = rules.effective_max_auto_publishes_per_hour();
                let mut filtered = false;
                let mut capped = false;
                loop {
                    if cancel.is_cancelled() || stop.is_cancelled() {
                        return Ok("stopped");
                    }
                    if !swarm
                        .backend_if_open()
                        .await
                        .is_some_and(|b| plan.owner.ptr_eq(&Arc::downgrade(&b)))
                    {
                        return Ok("owner changed");
                    }
                    // Finish looking for exact matches before waiting on publication slots.
                    if plan.files.is_empty() {
                        if automatic
                            && capped
                            && self.state.lock().await.status["deferred"]
                                .as_u64()
                                .unwrap_or_default()
                                > 0
                        {
                            return Ok("waiting for hourly limit");
                        }
                        if deferred.is_empty() {
                            return Ok("finished");
                        }
                        if swarm.backfill_revision(&key(&db, &vault).await?).await? != plan.policy {
                            return Ok("settings changed");
                        }
                        if !swarm.publication_slot_available(limit).await? {
                            self.state.lock().await.status["state"] =
                                json!("waiting for hourly limit");
                            tokio::select! {
                                _ = cancel.cancelled() => return Ok("stopped"),
                                _ = stop.cancelled() => return Ok("stopped"),
                                _ = tokio::time::sleep(std::time::Duration::from_secs(60)) => {}
                            }
                            continue;
                        }
                        self.state.lock().await.status["state"] = json!("running");
                        plan.files.push_back(deferred.pop_front().unwrap());
                    }
                    // Filter impossible matches once before opening files or loading credentials.
                    if automatic && !filtered {
                        if rules.auto_publish_enabled && !capped {
                            capped = !swarm.publication_slot_available(limit).await?;
                        }
                        if capped || !rules.auto_publish_enabled {
                            let sizes = swarm.active_release_sizes().await?;
                            let before = plan.files.len();
                            plan.files.retain(|item| sizes.contains(&item.length));
                            let count = before - plan.files.len();
                            let counter = if capped { "deferred" } else { "skipped" };
                            let mut s = self.state.lock().await;
                            s.status[counter] = json!(
                                s.status[counter].as_u64().unwrap_or_default() + count as u64
                            );
                            filtered = true;
                            continue;
                        }
                    }
                    let item = plan.files.pop_front().unwrap();
                    let _permit = gate().await?;
                    let signing_key = key(&db, &vault).await?;
                    if swarm.backfill_revision(&signing_key).await? != plan.policy {
                        return Ok("settings changed");
                    }
                    let mut rows = db.ingest_preview_candidates(Some(item.id.clone())).await?;
                    let fresh = if rows.len() == 1 {
                        season::group(&db, rows.pop().unwrap()).await?
                    } else {
                        None
                    };
                    let outcome = if let Some(input) =
                        fresh.filter(|r| fingerprint(r).as_ref() == item.approved.as_ref())
                    {
                        let module = swarm.clone();
                        let approved = plan.policy.clone();
                        let owner = plan.owner.clone();
                        // Keep hashing and cross-device copies off the async executor.
                        tokio::task::spawn_blocking(move || {
                            tokio::runtime::Handle::current().block_on(
                                module.backfill_import_for_owner(
                                    input,
                                    &signing_key,
                                    &approved,
                                    &owner,
                                ),
                            )
                        })
                        .await
                        .map_err(|_| refused("Backfill interrupted"))?
                    } else {
                        Ok(D::SkippedDisabled)
                    };
                    let counter = match outcome {
                        Ok(D::BlockedRateCap) if automatic => {
                            capped = true;
                            "deferred"
                        }
                        Ok(D::BlockedRateCap) if limit > 0 => {
                            deferred.push_back(item);
                            continue;
                        }
                        Ok(D::Publish) => "published",
                        Ok(D::CrossSeed) => "matched",
                        Ok(_) => "skipped",
                        Err(_) => "failed",
                    };
                    let mut state = self.state.lock().await;
                    state.status[counter] =
                        json!(state.status[counter].as_u64().unwrap_or_default() + 1);
                }
            }
            .await;
            let mut s = self.state.lock().await;
            s.status["state"] = json!(result.unwrap_or("blocked"));
            s.stop = None;
            if automatic {
                next = tokio::time::Instant::now() + self.interval;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn review_is_scoped_to_operator_policy_and_open_owner() {
        let dir = tempfile::tempdir().unwrap();
        let swarm = SwarmModule::new(
            monarr_swarm::SwarmConfig {
                enabled: true,
                data_dir: dir.path().join("profile"),
                listen_addr: "127.0.0.1:0".into(),
                ..Default::default()
            },
            EventBus::default(),
        );
        let backend = swarm.ensure_opened().await.unwrap();
        let policy = BackfillPolicy::default();
        let now = Instant::now();
        let mut plan = Plan {
            id: "reviewed".into(),
            files: VecDeque::new(),
            policy: policy.clone(),
            owner: Arc::downgrade(&backend),
            origin: Origin::Manual {
                reviewer: SecretString::new("operator-a"),
                expires: now + REVIEW_TTL,
            },
        };
        let body = json!({"plan_id":plan.id, "actor":"operator-a", "dry_run":false});
        assert!(plan.approved_by("operator-a", &body, &policy, &backend, now));
        assert!(!plan.approved_by("operator-b", &body, &policy, &backend, now));
        assert!(!plan.approved_by("operator-a", &body, &policy, &backend, now + REVIEW_TTL));
        assert!(!plan.approved_by(
            "operator-a",
            &json!({"plan_id":"other"}),
            &policy,
            &backend,
            now
        ));
        // A pending review holds no open database handle. A late worker
        // cannot open a profile or import into a replacement generation.
        drop(backend);
        let key = SecretString::new("unused");
        swarm
            .shutdown_graceful(std::time::Duration::from_secs(2))
            .await;
        assert!(swarm
            .backfill_import_for_owner(json!({}), &key, &policy, &plan.owner)
            .await
            .is_err());
        assert!(swarm.backend_if_open().await.is_none());
        let replacement = swarm.ensure_opened().await.unwrap();
        assert!(!plan.approved_by("operator-a", &body, &policy, &replacement, now));
        let error = swarm
            .backfill_import_for_owner(json!({}), &key, &policy, &plan.owner)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("owner changed"));
        plan.owner = Arc::downgrade(&replacement);
        plan.origin = Origin::Scheduled;
        assert!(!plan.approved_by("operator-a", &body, &policy, &replacement, now));
        drop(replacement);
        swarm
            .shutdown_graceful(std::time::Duration::from_secs(2))
            .await;
    }
}
