use super::{protocol::*, *};
use std::time::Duration;

struct Publisher<'a> {
    dir: &'a Directory,
    auth: Approved,
    journal: Journal,
    panel: Collector,
    pins: blake3::Hash,
}

impl<'a> Publisher<'a> {
    fn load(dir: &'a Directory) -> Option<Self> {
        let auth = Approved::load(dir, Utc::now())?;
        let raw = dir.read("witnesses.json", MAX).ok()?;
        let panel = Collector::open_epoch(&raw)?;
        let journal = Journal::load(dir, &auth, None, None)?;
        Some(Self {
            dir,
            auth,
            journal,
            panel,
            pins: blake3::hash(&raw),
        })
    }

    fn current(&self) -> Option<()> {
        self.auth
            .current(self.dir, &self.journal.ticket, Utc::now())?;
        (self.pins == blake3::hash(&self.dir.read("witnesses.json", MAX).ok()?)).then_some(())
    }

    async fn exchange<T: DeserializeOwned>(&self, step: Step) -> Option<Vec<T>> {
        let body = pack(&Message {
            ticket: self.journal.ticket.clone(),
            step,
        })?;
        self.current()?;
        let replies = self.panel.round(self.auth.ids(), &body).await?;
        self.current()?;
        replies
            .iter()
            .map(|b| serde_json::from_slice(b).ok())
            .collect()
    }

    // Identifies a successful check of this exact policy and route set.
    fn context(&self) -> ((u64, u32), blake3::Hash, blake3::Hash) {
        (self.journal.ticket.slot(), self.auth.raw, self.pins)
    }

    async fn tick(mut self, recheck: bool) -> Option<()> {
        if self.journal.installed() && !recheck {
            return self.current();
        }
        if self.journal.fresh {
            let peers = self.exchange::<Window>(Step::Probe).await?;
            // The slowest peer can move the proposal behind our last ticket
            // even when the local clock advanced. Do not pin that decision.
            self.journal.ticket = self
                .auth
                .common_time(&peers, self.journal.proposal_floor()?)?;
            self.current()?;
            self.journal.save(self.dir)?;
        }
        let ticket = &self.journal.ticket;
        let commits = self.exchange::<Commit>(Step::Commit).await?;
        self.auth.commits(ticket, &commits)?;
        let votes = self
            .exchange::<Vote>(Step::Seal {
                commits: commits.clone(),
            })
            .await?;
        let summary = self.auth.summary(ticket, &commits, &votes)?;
        let proofs = self.exchange::<Proof>(Step::Derive { votes }).await?;
        if !proofs
            .iter()
            .map(|p| p.id)
            .eq(self.auth.ids().iter().copied())
        {
            return None;
        }
        let slots = self
            .exchange::<Slot>(Step::Release {
                proofs: proofs.clone(),
            })
            .await?;
        let first = slots.first()?;
        if first.epoch != summary
            || slots
                .iter()
                .any(|s| s.epoch != summary || s.epoch_psk != first.epoch_psk)
        {
            return None;
        }
        first.verify(&self.auth, ticket, &proofs)?;
        self.current()?;
        let closing = ticket.clone();
        self.journal.install(self.dir, &pack(first)?, || {
            self.auth.current(self.dir, &closing, Utc::now())?;
            (self.pins == blake3::hash(&self.dir.read("witnesses.json", MAX).ok()?)).then_some(())
        })?;
        self.current()
    }
}

// One command for service managers with --once, or a resident UTC scheduler.
// Authorization, roster and each TLS pin are read again on every pass.
pub(crate) async fn publish(dir: Directory, once: bool) -> io::Result<()> {
    let mut previous = None;
    let mut verified = None;
    loop {
        let publisher = Publisher::load(&dir);
        let slot = publisher.as_ref().map(|p| p.journal.ticket.slot());
        let context = publisher.as_ref().map(Publisher::context);
        let published = match publisher {
            None => false,
            Some(p) => p.tick(once || verified != context).await.is_some(),
        };
        verified = if published { context } else { None };
        if once {
            return published
                .then_some(())
                .ok_or_else(|| io::Error::other("epoch publication held"));
        }
        let status = (slot, published);
        if previous != Some(status) {
            eprintln!(
                "{}",
                if published {
                    "epoch published"
                } else {
                    "epoch publication held"
                }
            );
            previous = Some(status);
        }
        let until_midnight = DAY - Utc::now().timestamp().rem_euclid(DAY);
        tokio::time::sleep(Duration::from_secs(until_midnight.min(15) as u64)).await;
    }
}
