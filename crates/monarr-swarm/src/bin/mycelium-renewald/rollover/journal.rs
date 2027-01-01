//! One journal per swarm authority, independent of all member journals.
//! Once a witness releases a summary vote, a crash must not permit it to
//! sign a competing summary for the same slot. Never persist ephemeral keys.
use super::{protocol::*, *};

const RECORD: &str = "epoch-round.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Cached {
    pub commits: Vec<Commit>,
    pub votes: Vec<Vote>,
    pub slot: Slot,
    pub proof: Proof,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Journal {
    owner: Option<Uuid>,
    history: Vec<String>,
    pub ticket: Ticket,
    #[serde(skip)]
    pub fresh: bool,
    // A fresh proposal has not replaced the preceding ticket on disk.
    // Reconstruct its lower bound from that ticket on every probe.
    #[serde(skip)]
    prior_issue: i64,
    pub locked: bool,
    pub cached: Option<Box<Cached>>,
    predecessor: Option<String>,
    approved: Option<String>,
    published: bool,
}

fn file_hash(dir: &Directory, day: u64) -> Option<Option<String>> {
    match dir.epoch(day) {
        Ok(buf) => Some(Some(digest(&buf))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Some(None),
        Err(_) => None,
    }
}

impl Journal {
    pub fn save(&self, dir: &Directory) -> Option<()> {
        dir.save_round(&pack(self)?).ok()
    }

    pub fn load(
        dir: &Directory,
        auth: &Approved,
        owner: Option<Uuid>,
        request: Option<&Ticket>,
    ) -> Option<Self> {
        let prior: Option<Self> = match dir.read(RECORD, 2 * 1024 * 1024) {
            Ok(raw) => Some(serde_json::from_slice(&raw).ok()?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(_) => return None,
        };
        let latest = auth.ticket(auth.now)?;
        let history = auth.roster.history();
        let same = prior
            .as_ref()
            .filter(|old| old.ticket.slot() == latest.slot());
        let ticket = auth.ticket(
            same.map(|j| j.ticket.issued_at)
                .or_else(|| request.map(|t| t.issued_at))
                .unwrap_or(auth.now),
        )?;
        if request.is_some_and(|t| t != &ticket) {
            return None;
        }
        let current = file_hash(dir, ticket.day)?;
        let mut predecessor = None;
        let prior_issue = prior.as_ref().map_or(0, |old| old.ticket.issued_at);
        if let Some(old) = prior {
            if old.owner != owner
                || old.ticket.swarm_id != ticket.swarm_id
                || old.ticket.slot() > ticket.slot()
                || old.history.is_empty()
                || old.history.last()? != &old.ticket.governance_digest
                || !history.starts_with(&old.history)
                || old.ticket.issued_at > ticket.issued_at
                || old.published && old.approved.is_none()
                || old.cached.is_some() && (!old.locked || owner.is_none())
            {
                return None;
            }
            if old.ticket.day == ticket.day {
                // In the small interval between journal sync and publication
                // either exact file is admissible. A deleted published file
                // is a withdrawal, never an invitation to republish.
                let known = current == old.predecessor && !old.published
                    || current.is_some() && current == old.approved;
                if !known {
                    return None;
                }
                if old.ticket.slot() == ticket.slot() {
                    return (old.ticket == ticket && old.history == history).then_some(old);
                }
                predecessor = current.clone();
            }
        }
        if current != predecessor {
            return None;
        }
        let j = Self {
            owner,
            history,
            fresh: true,
            prior_issue,
            ticket,
            locked: false,
            cached: None,
            predecessor,
            approved: None,
            published: false,
        };
        // A publisher waits for the authorization windows to intersect
        // before making the first ticket durable. A witness never proposes.
        if owner.is_some() && request.is_some() {
            j.save(dir)?;
        }
        Some(j)
    }

    // A probe cannot replace an existing decision for this exact slot.
    pub fn proposal_floor(&self) -> Option<i64> {
        self.fresh.then_some(self.prior_issue)
    }

    pub fn installed(&self) -> bool {
        self.published
    }

    pub fn install(
        &mut self,
        dir: &Directory,
        raw: &[u8],
        check: impl FnOnce() -> Option<()>,
    ) -> Option<()> {
        let hash = digest(raw);
        if self.approved.as_ref().is_some_and(|prior| prior != &hash) {
            return None;
        }
        let day = self.ticket.day;
        let current = file_hash(dir, day)?;
        if self.published {
            return (current.as_ref() == Some(&hash)).then_some(());
        }
        if self.approved.is_none() {
            if current != self.predecessor {
                return None;
            }
            self.approved = Some(hash);
            self.save(dir)?;
        }
        if current != self.approved {
            if current != self.predecessor {
                return None;
            }
            dir.publish_checked(day, raw, check).ok()?;
        }
        if file_hash(dir, day)? != self.approved {
            return None;
        }
        self.published = true;
        self.save(dir)
    }
}
