use super::*;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Message {
    pub ticket: Ticket,
    pub step: Step,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "step", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Step {
    Probe,
    Commit,
    Seal { commits: Vec<Commit> },
    Derive { votes: Vec<Vote> },
    Release { proofs: Vec<Proof> },
}

#[derive(Deserialize, Serialize, Clone, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Vote {
    pub seal: Seal,
    pub signature: WitnessSignature,
}

// No key ever appears in a commit, sealed response or confirmation.
// A separate release request proves every approved participant agreed.
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Proof {
    pub id: Uuid,
    pub signature: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Slot {
    pub epoch: Summary,
    #[serde(serialize_with = "serialize_private_key")]
    pub epoch_psk: SecretString,
}

// Limited to the private journal, protected daily file and authorized
// release over a separately pinned TLS connection. No Debug implementation.
fn serialize_private_key<S: serde::Serializer>(
    value: &SecretString,
    s: S,
) -> Result<S::Ok, S::Error> {
    s.serialize_str(value.expose_secret())
}

impl Slot {
    pub fn confirmation(&self, ticket: &Ticket) -> Option<Vec<u8>> {
        let mut raw = Zeroizing::new([0u8; 32]);
        let text = self.epoch_psk.expose_secret();
        if text.len() != 44
            || STANDARD.decode_slice(text, &mut raw[..]).ok()? != 32
            || *raw == [0; 32]
        {
            return None;
        }
        canonical_json_bytes(&(BODY, ticket, &self.epoch, digest(&raw[..]))).ok()
    }

    pub fn verify(&self, approved: &Approved, t: &Ticket, proofs: &[Proof]) -> Option<()> {
        self.epoch.verify(&t.swarm_id, approved.all()).ok()?;
        if self.epoch.committed_cert_ids != t.participants
            || self.epoch.revealed_cert_ids != t.participants
            || self.epoch.issued_at != DateTime::from_timestamp(t.issued_at, 0)?
            || (self.epoch.day, self.epoch.rev) != t.slot()
            || !self
                .epoch
                .quorum_sigs
                .iter()
                .map(|s| s.signer_cert_id)
                .eq(t.participants.iter().copied())
            || !proofs
                .iter()
                .map(|p| p.id)
                .eq(t.participants.iter().copied())
        {
            return None;
        }
        let bytes = self.confirmation(t)?;
        for p in proofs {
            let cert = approved.cert(p.id)?;
            let pk = decode_ed25519_pubkey_b64(&cert.ed25519_pubkey_b64).ok()?;
            verify_ed25519_b64(&pk, &bytes, &p.signature).ok()?;
        }
        Some(())
    }
}

impl Approved {
    pub fn commits(&self, t: &Ticket, commits: &[Commit]) -> Option<()> {
        if !commits
            .iter()
            .map(|c| c.cert_id)
            .eq(self.ids().iter().copied())
        {
            return None;
        }
        for c in commits {
            c.verify(&t.swarm_id, t.day, t.revision, self.all()).ok()?;
            if self
                .ids()
                .iter()
                .any(|id| *id != c.cert_id && !c.peer_ephem_pks_b64.contains_key(id))
            {
                return None;
            }
        }
        Some(())
    }

    pub fn summary(&self, t: &Ticket, commits: &[Commit], votes: &[Vote]) -> Option<Summary> {
        self.commits(t, commits)?;
        if !votes
            .iter()
            .map(|v| v.seal.sender_cert_id)
            .eq(self.ids().iter().copied())
        {
            return None;
        }
        for v in votes {
            let id = v.seal.sender_cert_id;
            v.seal
                .verify(&t.swarm_id, t.day, t.revision, self.all())
                .ok()?;
            if v.signature.signer_cert_id != id
                || !v
                    .seal
                    .sealed_shares
                    .keys()
                    .eq(self.ids().iter().filter(|&&other| other != id))
                || v.seal
                    .sealed_shares
                    .iter()
                    .any(|(recipient, s)| s.recipient_cert_id != *recipient)
            {
                return None;
            }
        }
        let mut summary = Summary::sign_quorum(
            &t.swarm_id,
            t.day,
            t.revision,
            t.participants.clone(),
            t.participants.clone(),
            commits,
            &[],
            DateTime::from_timestamp(t.issued_at, 0)?,
        )
        .ok()?;
        summary.quorum_sigs = votes.iter().map(|v| v.signature.clone()).collect();
        summary.verify(&t.swarm_id, self.all()).ok()?;
        Some(summary)
    }
}

// A preflight has no side effects. Establish an integer second permitted by
// every independent authority before anyone pins a first vote for this day.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Window {
    id: Uuid,
    earliest: i64,
    latest: i64,
}

impl Approved {
    pub fn window(&self, id: Uuid, floor: i64) -> Option<Window> {
        let ceil = |at: DateTime<Utc>| at.timestamp() + i64::from(at.timestamp_subsec_nanos() != 0);
        let mut earliest = self
            .policy
            .valid_from
            .max(floor)
            .max(self.now.div_euclid(DAY) * DAY)
            .max(ceil(self.roster.effective_at()))
            .max(ceil(self.policy.genesis.payload.not_before_utc));
        for id in self.ids() {
            earliest = earliest.max(ceil(self.cert(*id)?.issued_at));
        }
        self.ticket(earliest)?;
        Some(Window {
            id,
            earliest,
            latest: self.now,
        })
    }

    pub fn common_time(&self, windows: &[Window], floor: i64) -> Option<Ticket> {
        if !windows.iter().map(|w| w.id).eq(self.ids().iter().copied()) {
            return None;
        }
        let at = windows.iter().map(|w| w.latest).min()?.min(self.now);
        if at < floor
            || windows
                .iter()
                .any(|w| w.earliest > at || w.latest.abs_diff(self.now) > 60)
        {
            return None;
        }
        self.ticket(at)
    }
}
