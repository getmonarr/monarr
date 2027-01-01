use super::{journal::Cached, protocol::*, *};

const CONFIG: &str = "config.json";
const KEY: &str = "witness.der";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    id: Uuid,
    token: SecretString,
}

struct Running {
    ticket: Ticket,
    session: PskEpochSession,
    vote: Option<(Vec<Commit>, Vote)>,
}

pub(crate) struct Signer {
    id: Uuid,
    config: blake3::Hash,
    key: blake3::Hash,
    running: Option<Running>,
}

impl Signer {
    pub(crate) fn open(dir: &Directory) -> Option<(Self, blake3::Hash)> {
        let config = dir.read(CONFIG, 8192).ok()?;
        let cfg: Config = serde_json::from_slice(&config).ok()?;
        let token = cfg.token.expose_secret();
        if !(32..=4096).contains(&token.len())
            || !token.bytes().all(|b| b.is_ascii_graphic())
            || ["cap1.", "scap1.", "svch1."]
                .iter()
                .any(|s| token.starts_with(s))
        {
            return None;
        }
        let key = SwarmSigningKey::from_pkcs8_der(dir.read(KEY, 4096).ok()?).ok()?;
        Some((
            Self {
                id: cfg.id,
                config: blake3::hash(&config),
                key: blake3::hash(key.pkcs8_der()),
                running: None,
            },
            blake3::hash(token.as_bytes()),
        ))
    }

    fn key(&self, dir: &Directory) -> Option<SwarmSigningKey> {
        let der = dir.read(KEY, 4096).ok()?;
        if self.key != blake3::hash(&der)
            || self.config != blake3::hash(&dir.read(CONFIG, 8192).ok()?)
        {
            return None;
        }
        SwarmSigningKey::from_pkcs8_der(der).ok()
    }

    pub(crate) fn respond(&mut self, dir: &Directory, body: &[u8]) -> Option<Vec<u8>> {
        self.dispatch(dir, body, Utc::now)
    }

    pub(super) fn dispatch(
        &mut self,
        dir: &Directory,
        body: &[u8],
        now: impl Fn() -> DateTime<Utc>,
    ) -> Option<Vec<u8>> {
        let Message { ticket, step } = serde_json::from_slice(body).ok()?;
        let auth = Approved::load(dir, now())?;
        let key = self.key(dir)?;
        let cert = auth.cert(self.id)?;
        if cert.ed25519_pubkey_b64 != key.public_key_b64() {
            return None;
        }
        if matches!(step, Step::Probe) {
            let local = auth.ticket(auth.now)?;
            if local
                != (Ticket {
                    issued_at: auth.now,
                    ..ticket
                })
            {
                return None;
            }
            // The last retained ticket can be newer than this process's
            // clock or another peer's clock. This read never writes a vote.
            let journal = Journal::load(dir, &auth, Some(self.id), None)?;
            let window = auth.window(self.id, journal.proposal_floor()?)?;
            auth.current(dir, &local, now())?;
            self.key(dir)?;
            return serde_json::to_vec(&window).ok();
        }
        let mut j = Journal::load(dir, &auth, Some(self.id), Some(&ticket))?;
        let index = auth.ids().binary_search(&self.id).ok()?;
        if self.running.as_ref().is_some_and(|r| r.ticket != ticket) {
            self.running = None;
        }
        let mut result = match step {
            Step::Probe => return None,
            Step::Commit => {
                if let Some(cache) = &j.cached {
                    pack(cache.commits.get(index)?)?
                } else {
                    if self.running.is_none() {
                        if j.locked {
                            return None;
                        }
                        let session = PskEpochSession::start_round1(
                            &ticket.swarm_id,
                            ticket.day,
                            ticket.revision,
                            cert.clone(),
                            key,
                            auth.all(),
                        )
                        .ok()?;
                        self.running = Some(Running {
                            ticket: ticket.clone(),
                            session,
                            vote: None,
                        });
                    }
                    pack(self.running.as_ref()?.session.round1_commit())?
                }
            }
            Step::Seal { commits } => {
                if let Some(cache) = &j.cached {
                    if cache.commits != commits {
                        return None;
                    }
                    pack(cache.votes.get(index)?)?
                } else {
                    let running = self.running.as_mut()?;
                    if running.vote.is_none() {
                        if j.locked || commits.get(index)? != running.session.round1_commit() {
                            return None;
                        }
                        auth.commits(&ticket, &commits)?;
                        let seal = running
                            .session
                            .produce_round2_seal(&commits, auth.all())
                            .ok()?;
                        // One detached vote. The existing summary verifier
                        // rejects this until combined with the other votes.
                        let mut summary = Summary::sign_quorum(
                            &ticket.swarm_id,
                            ticket.day,
                            ticket.revision,
                            ticket.participants.clone(),
                            ticket.participants.clone(),
                            &commits,
                            &[(key, cert.clone())],
                            DateTime::from_timestamp(ticket.issued_at, 0)?,
                        )
                        .ok()?;
                        let vote = Vote {
                            seal,
                            signature: summary.quorum_sigs.pop()?,
                        };
                        j.locked = true;
                        j.save(dir)?;
                        running.vote = Some((commits.clone(), vote));
                    }
                    let (pinned, vote) = running.vote.as_ref()?;
                    if !j.locked || pinned != &commits {
                        return None;
                    }
                    pack(vote)?
                }
            }
            Step::Derive { votes } => {
                if !j.locked {
                    return None;
                }
                if j.cached.is_none() {
                    let (commits, own) = self.running.as_ref()?.vote.as_ref()?;
                    if votes.get(index)? != own {
                        return None;
                    }
                    let epoch = auth.summary(&ticket, commits, &votes)?;
                    let seals: Vec<_> = votes.iter().map(|v| v.seal.clone()).collect();
                    let commits = commits.clone();
                    let secret = self
                        .running
                        .take()?
                        .session
                        .finalize_psk(&commits, &seals, &epoch, auth.all())
                        .ok()?;
                    let slot = Slot {
                        epoch,
                        epoch_psk: SecretString::new(STANDARD.encode(&secret[..])),
                    };
                    let proof = Proof {
                        id: self.id,
                        signature: key.sign_b64(&slot.confirmation(&ticket)?),
                    };
                    j.cached = Some(Box::new(Cached {
                        commits,
                        votes: votes.clone(),
                        slot,
                        proof,
                    }));
                    j.save(dir)?;
                }
                let cached = j.cached.as_ref()?;
                if votes != cached.votes {
                    return None;
                }
                pack(&cached.proof)?
            }
            Step::Release { proofs } => {
                let cached = j.cached.as_ref()?;
                cached.slot.verify(&auth, &ticket, &proofs)?;
                let raw = pack(&cached.slot)?;
                auth.current(dir, &ticket, now())?;
                self.key(dir)?;
                j.install(dir, &raw, || {
                    auth.current(dir, &ticket, now())?;
                    self.key(dir)?;
                    Some(())
                })?;
                raw
            }
        };
        auth.current(dir, &ticket, now())?;
        self.key(dir)?;
        Some(std::mem::take(&mut *result))
    }
}
