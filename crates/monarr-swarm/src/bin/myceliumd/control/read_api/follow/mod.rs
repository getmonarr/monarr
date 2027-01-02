//! Confirmed, owner-local subscriptions. Only a follow can consult the
//! existing catalog. Unfollow, receipts and replay do not depend on a
//! release still being available. Nothing here starts transfer or lease work.
mod store;

use super::{page::opaque_id, signed, verifies, Daemon, Session};
use crate::journal::Journal;
use monarr_swarm::catalog::{ReleaseManifest, SwarmCatalogEngine};
use mycelium_api::follow::{
    Action, Authorization, Call, Command, Plan, Purpose, Receipt, Target, View, PLAN_SECONDS,
};
use mycelium_api::{nonce, now, Error, Grant, Message, Release, Result, Scope, Signed, Storage};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const MAX_LISTED: usize = 256;
pub(super) const MAX_PLANS: usize = 16;

struct Pending {
    plan: Plan,
    position: Option<u64>,
    epoch: Option<u64>,
    created: Instant,
}

impl Pending {
    fn live(&self, current: u64) -> bool {
        self.plan.expires_at > current
            && self.plan.expires_at <= current.saturating_add(PLAN_SECONDS)
            && self.created.elapsed() < Duration::from_secs(PLAN_SECONDS)
    }
}

#[derive(Default)]
struct Window {
    // Never accept a raw catalog sequence, path or hash from a client.
    listed: VecDeque<(Target, u64)>,
    plans: HashMap<String, Pending>,
}

impl Window {
    fn prune(&mut self) -> Result<()> {
        let current = now()?;
        self.plans.retain(|_, p| p.live(current));
        Ok(())
    }

    fn position(&self, command: &Command) -> Result<Option<u64>> {
        match command {
            Command::PreviewAction { change, .. } if change.action == Action::Unfollow => Ok(None),
            Command::PreviewAction { change, .. } => self
                .listed
                .iter()
                .find(|(target, _)| target == &change.target)
                .map(|(_, seq)| Some(*seq))
                .ok_or(Error::RefreshCatalog),
            Command::CommitAction {
                confirmation,
                request_id,
                digest,
            } => {
                let pending = self.plans.get(confirmation).ok_or(Error::StalePreview)?;
                if *request_id != pending.plan.request_id || *digest != pending.plan.fingerprint() {
                    return Err(Error::StalePreview);
                }
                Ok(pending.position)
            }
            _ => Err(Error::InvalidRequest),
        }
    }
}

/// Always acquire the owner journal before this lock. Only short synchronous
/// sections may hold either guard. Revocation clears all volatile grant state.
#[derive(Default)]
pub(super) struct Follows(Mutex<HashMap<String, Window>>);

impl Follows {
    fn with_window<T>(
        &self,
        grant: &Grant,
        run: impl FnOnce(&mut Window) -> Result<T>,
    ) -> Result<T> {
        let mut windows = self.0.lock().map_err(|_| Error::OwnerUnavailable)?;
        let window = windows.entry(grant.id.clone()).or_default();
        window.prune()?;
        run(window)
    }

    pub(super) fn forget(&self, id: &str) {
        if let Ok(mut windows) = self.0.lock() {
            windows.remove(id);
        }
    }

    pub(super) fn listed(
        &self,
        grant: &Grant,
        rows: &[Release],
        positions: Vec<u64>,
    ) -> Result<()> {
        self.with_window(grant, |window| {
            for (r, seq) in rows.iter().zip(positions) {
                window.listed.retain(|(target, _)| target.id != r.id);
                window.listed.push_back((
                    Target {
                        id: r.id.clone(),
                        revision: r.revision.clone(),
                    },
                    seq,
                ));
                if window.listed.len() > MAX_LISTED {
                    window.listed.pop_front();
                }
            }
            Ok(())
        })
    }
}

// Present only for the exact active revision verified in the current
// catalog actor turn. The epoch also detects a withdrawal and restoration.
struct Listed {
    manifest: ReleaseManifest,
    epoch: u64,
}

impl Listed {
    fn matches(&self, db: &Journal, target: &Target, sequence: u64) -> bool {
        let payload = self.manifest.payload();
        payload.log_seq == sequence
            && opaque_id(db, "id", &payload.raw_info_sha256) == target.id
            && opaque_id(db, "revision", self.manifest.publisher_sig_b64()) == target.revision
    }
}

impl Daemon {
    pub(crate) fn with_follows(mut self, enabled: bool) -> std::io::Result<Self> {
        if enabled {
            let readers = self
                .readers
                .as_mut()
                .ok_or_else(|| std::io::Error::other("follow socket requires reader"))?;
            readers.follows = Some(Follows::default());
        }
        Ok(self)
    }

    fn follows(&self) -> Result<&Follows> {
        self.readers
            .as_ref()
            .and_then(|r| r.follows.as_ref())
            .ok_or(Error::FollowDisabled)
    }

    fn validate_follow(&self, session: &Session, call: &Signed<Call>) -> Result<()> {
        self.follows()?;
        if session.required != Scope::Follows {
            return Err(Error::ScopeRequired);
        }
        if call.body.session != session.welcome.fingerprint() {
            return Err(Error::StaleSession);
        }
        if !verifies(&session.grant.client, &call.body.bytes(), &call.signature) {
            return Err(Error::ReaderDenied);
        }
        let operator = session
            .grant
            .follow_operator
            .as_deref()
            .ok_or(Error::ScopeRequired)?;
        let proof = &call.body.authorization;
        if !verifies(operator, &proof.body.bytes(), &proof.signature) {
            return Err(Error::OperatorDenied);
        }
        proof.body.validate(&session.grant, now()?)?;
        drop(self.authorize(session)?);
        Ok(())
    }

    pub(super) async fn follow_once(
        self: &Arc<Self>,
        session: Session,
        call: Signed<Call>,
    ) -> Result<Signed<Receipt>> {
        self.validate_follow(&session, &call)?;
        let storage = self.reader_storage(&session.grant).await?;
        let call = call.body;
        let proof = &call.authorization.body;
        let grant = &session.grant;
        let position = {
            let db = self.authorize(&session)?;
            proof.validate(grant, now()?)?;
            let ready = match &proof.command {
                Command::GetSnapshot {} => Some(store::snapshot(&db, grant)?),
                Command::ListEvents { after, limit } => {
                    Some(store::events(&db, grant, after, *limit)?)
                }
                Command::GetOperation { .. } => Some(
                    store::prior(&db, grant, &proof.command)?.ok_or(Error::OperationNotFound)?,
                ),
                Command::CommitAction { .. } => store::prior(&db, grant, &proof.command)?,
                Command::PreviewAction { .. } => None,
            };
            if let Some(view) = ready {
                return attest(&db, &session, &call, view);
            }
            self.follows()?
                .with_window(grant, |window| window.position(&proof.command))?
        };
        let Some(sequence) = position else {
            return self.finish_follow(session, call, None);
        };
        if matches!(storage, Storage::Offline {}) {
            return Err(Error::StorageUnavailable);
        }
        let backend = self
            .swarm
            .backend_if_open()
            .await
            .ok_or(Error::CatalogUnavailable)?;
        let engine = SwarmCatalogEngine::from_db(backend.catalog_db().clone());
        let owner = Arc::clone(self);
        engine
            .with_reader_release(sequence, move |manifest, epoch| {
                owner.finish_follow(
                    session,
                    call,
                    manifest.map(|manifest| Listed { manifest, epoch }),
                )
            })
            .await
            .map_err(|_| Error::CatalogUnavailable)?
    }

    fn finish_follow(
        &self,
        session: Session,
        call: Call,
        listed: Option<Listed>,
    ) -> Result<Signed<Receipt>> {
        let db = self.authorize(&session)?;
        let grant = &session.grant;
        let proof = &call.authorization.body;
        proof.validate(grant, now()?)?;
        // Another connection may have committed while we waited on the
        // catalog. The durable receipt wins even if its preview has gone.
        if let Some(view) = store::prior(&db, grant, &proof.command)? {
            return attest(&db, &session, &call, view);
        }
        let view = self.follows()?.with_window(grant, |window| {
            window.decide(&db, &session, proof, listed.as_ref())
        })?;
        attest(&db, &session, &call, view)
    }
}

fn attest(db: &Journal, session: &Session, call: &Call, view: View) -> Result<Signed<Receipt>> {
    let current = now()?;
    let proof = &call.authorization.body;
    proof.validate(&session.grant, current)?;
    if session.welcome.expires_at <= current {
        return Err(Error::StaleSession);
    }
    view.validate(&proof.command, &session.welcome, current)?;
    Ok(signed(
        db,
        Receipt {
            call_digest: call.fingerprint(),
            view,
        },
    ))
}

impl Window {
    fn decide(
        &mut self,
        db: &Journal,
        session: &Session,
        proof: &Authorization,
        listed: Option<&Listed>,
    ) -> Result<View> {
        let grant = &session.grant;
        let position = self.position(&proof.command)?;
        let epoch = listed.map(|row| row.epoch);
        match &proof.command {
            Command::PreviewAction { change, request_id } => {
                let title = match (position, listed) {
                    (Some(seq), Some(row)) if row.matches(db, &change.target, seq) => {
                        Some(row.manifest.payload().title.clone())
                    }
                    (None, None) if change.action == Action::Unfollow => None,
                    _ => return Err(Error::RefreshCatalog),
                };
                // A lost preview response must not consume another slot or
                // mint a second confirmation for the same request.
                if let Some(old) = self
                    .plans
                    .values()
                    .find(|p| p.plan.request_id == *request_id)
                {
                    if old.plan.change != *change {
                        return Err(Error::RequestConflict);
                    }
                    if old.epoch != epoch
                        || old.position != position
                        || old.plan.base_sequence != store::preview_sequence(db, grant, change)?
                    {
                        return Err(Error::StalePreview);
                    }
                    return Ok(View::Preview {
                        digest: old.plan.fingerprint(),
                        plan: old.plan.clone(),
                    });
                }
                let base_sequence = store::preview_sequence(db, grant, change)?;
                // Another installation for this operator may have changed
                // the set. Obsolete confirmations must not occupy all slots.
                self.plans.retain(|_, old| {
                    old.plan.base_sequence == base_sequence
                        && (old.epoch.is_none() || epoch.is_none() || old.epoch == epoch)
                });
                if self.plans.len() >= MAX_PLANS {
                    return Err(Error::FollowLimit);
                }
                let plan = Plan {
                    change: change.clone(),
                    title,
                    request_id: request_id.clone(),
                    confirmation: nonce(),
                    grant_digest: grant.fingerprint(),
                    generation: session.welcome.generation.clone(),
                    base_sequence,
                    expires_at: now()?.saturating_add(PLAN_SECONDS),
                    purpose: Purpose::PrivateSubscription,
                    payload_bytes: 0,
                    credits: 0,
                };
                self.plans.insert(
                    plan.confirmation.clone(),
                    Pending {
                        plan: plan.clone(),
                        position,
                        epoch,
                        created: Instant::now(),
                    },
                );
                Ok(View::Preview {
                    digest: plan.fingerprint(),
                    plan,
                })
            }
            Command::CommitAction { confirmation, .. } => {
                let quote = self.plans.get(confirmation).ok_or(Error::StalePreview)?;
                if quote.epoch != epoch
                    || quote.plan.grant_digest != grant.fingerprint()
                    || quote.plan.generation != session.welcome.generation
                    || !match (position, listed) {
                        (Some(seq), Some(row)) => row.matches(db, &quote.plan.change.target, seq),
                        (None, None) => quote.plan.change.action == Action::Unfollow,
                        _ => false,
                    }
                {
                    return Err(Error::StalePreview);
                }
                let result = store::commit(db, session, proof, quote)?;
                // Every quote for this grant now has an obsolete base.
                self.plans.clear();
                Ok(result)
            }
            _ => Err(Error::InvalidRequest),
        }
    }
}
