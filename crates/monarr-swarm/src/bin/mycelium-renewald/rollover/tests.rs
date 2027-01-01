use super::{protocol::*, *};
use monarr_swarm_crypto::{generate_x25519_pubkey_b64, genesis::GenesisSupernode};
use serde_json::{json, Value};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use tempfile::TempDir;

struct Host {
    path: TempDir,
    dir: Directory,
    signer: Signer,
}

impl Host {
    fn write(&self, name: &str, bytes: &[u8]) {
        private(&self.path, name, bytes)
    }

    fn restart(&mut self) {
        self.signer = Signer::open(&self.dir).unwrap().0;
    }
}

fn private(folder: &TempDir, name: &str, bytes: &[u8]) {
    let path = folder.path().join(name);
    fs::write(&path, bytes).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

struct Lab {
    hosts: Vec<Host>,
    policy: Value,
    now: DateTime<Utc>,
}

impl Lab {
    fn new() -> Self {
        let start = DateTime::<Utc>::from_timestamp(21_000 * DAY, 0).unwrap();
        let now = start + chrono::Duration::days(1);
        let root = SwarmSigningKey::generate().unwrap();
        let mut keys: Vec<_> = (0..6)
            .map(|_| (Uuid::new_v4(), SwarmSigningKey::generate().unwrap()))
            .collect();
        keys.sort_by_key(|s| s.0);
        let seeds = keys
            .iter()
            .map(|(id, k)| GenesisSupernode {
                cert_id: *id,
                ed25519_pubkey_b64: k.public_key_b64(),
                x25519_pubkey_b64: generate_x25519_pubkey_b64().unwrap(),
                capmail_commitment: "ab".repeat(32),
                invite_quota: 1,
            })
            .collect();
        let g = SwarmGenesis::new(root.public_key_b64(), "cd".repeat(32), start, seeds, vec![])
            .unwrap();
        let policy = json!({
            "genesis":g.sign_genesis(&root).unwrap(), "swarm_id":g.swarm_id_hex().unwrap(),
            "governance_generation":0,"valid_from":now.timestamp(),"valid_until":now.timestamp()+4*DAY,
            "participants":keys.iter().take(3).map(|k|k.0).collect::<Vec<_>>(), "revision":1
        });
        let hosts = keys
            .into_iter()
            .take(3)
            .map(|(id, key)| {
                let path = TempDir::new().unwrap();
                fs::set_permissions(path.path(), fs::Permissions::from_mode(0o700)).unwrap();
                let dir = Directory::open(path.path()).unwrap();
                private(&path, POLICY, &pack(&policy).unwrap());
                private(&path, "witness.der", key.pkcs8_der());
                private(
                    &path,
                    "config.json",
                    &pack(&json!({"id":id,"token":Uuid::new_v4().simple().to_string()})).unwrap(),
                );
                let signer = Signer::open(&dir).unwrap().0;
                Host { path, dir, signer }
            })
            .collect();
        Self { hosts, policy, now }
    }

    fn ticket(&self) -> Ticket {
        Approved::load(&self.hosts[0].dir, self.now)
            .unwrap()
            .ticket(self.now.timestamp())
            .unwrap()
    }

    fn send<T: DeserializeOwned>(&mut self, n: usize, ticket: &Ticket, step: Step) -> Option<T> {
        let body = pack(&Message {
            ticket: ticket.clone(),
            step,
        })?;
        let h = &mut self.hosts[n];
        let response = h.signer.dispatch(&h.dir, &body, || self.now)?;
        serde_json::from_slice(&response).ok()
    }

    fn commits(&mut self, t: &Ticket) -> Vec<Commit> {
        (0..3)
            .map(|n| self.send(n, t, Step::Commit).unwrap())
            .collect()
    }
    fn votes(&mut self, t: &Ticket, c: &[Commit]) -> Vec<Vote> {
        (0..3)
            .map(|n| {
                self.send(
                    n,
                    t,
                    Step::Seal {
                        commits: c.to_vec(),
                    },
                )
                .unwrap()
            })
            .collect()
    }
    fn proofs(&mut self, t: &Ticket, v: &[Vote]) -> Vec<Proof> {
        (0..3)
            .map(|n| self.send(n, t, Step::Derive { votes: v.to_vec() }).unwrap())
            .collect()
    }
    fn finish(&mut self, t: &Ticket, proofs: Vec<Proof>) -> String {
        let mut hashes = std::collections::BTreeSet::new();
        for n in 0..3 {
            let slot: Slot = self
                .send(
                    n,
                    t,
                    Step::Release {
                        proofs: proofs.clone(),
                    },
                )
                .unwrap();
            let raw = self.hosts[n].dir.epoch(t.day).unwrap();
            assert!(pack(&slot).unwrap().as_slice() == raw.as_slice());
            hashes.insert(digest(slot.epoch_psk.expose_secret().as_bytes()));
        }
        assert_eq!(hashes.len(), 1);
        hashes.pop_first().unwrap()
    }
    fn advance_revision(&mut self) {
        self.policy["revision"] = json!(2);
        for h in &self.hosts {
            h.write(POLICY, &pack(&self.policy).unwrap());
        }
    }
}

#[tokio::test]
async fn four_utc_days_generate_fresh_shared_keys_and_stop_at_expiry() {
    let mut lab = Lab::new();
    let mut keys = std::collections::BTreeSet::new();
    let first = lab.ticket();
    for _ in 0..4 {
        let t = lab.ticket();
        let c = lab.commits(&t);
        let votes = lab.votes(&t, &c);
        let proofs = lab.proofs(&t, &votes);
        // No release before every derived-key receipt has arrived.
        for h in &mut lab.hosts {
            assert!(h.dir.epoch(t.day).is_err());
            h.restart();
        }
        let key = lab.finish(&t, proofs.clone());
        assert!(keys.insert(key.clone()));
        assert!(lab.commits(&t) == c && lab.votes(&t, &c) == votes);
        assert!(lab.finish(&t, proofs) == key);
        lab.now += chrono::Duration::days(1);
        assert!(lab.send::<Commit>(0, &t, Step::Commit).is_none());
    }
    let mut expired = first.clone();
    expired.day += 4;
    expired.issued_at += 4 * DAY;
    assert!(lab.send::<Commit>(0, &expired, Step::Commit).is_none());
    lab.now -= chrono::Duration::days(4);
    assert!(lab.send::<Commit>(0, &first, Step::Commit).is_none());
}

#[tokio::test]
async fn require_own_commit_and_seal_then_all_receipts_for_the_same_secret() {
    let mut lab = Lab::new();
    let t = lab.ticket();
    let mut wrong = t.clone();
    wrong.revision += 1;
    assert!(lab.send::<Commit>(0, &wrong, Step::Commit).is_none());
    wrong = t.clone();
    wrong.governance_digest = "00".repeat(32);
    assert!(lab.send::<Commit>(0, &wrong, Step::Commit).is_none());
    let c = lab.commits(&t);
    let mut duplicate = c.clone();
    duplicate[1] = duplicate[0].clone();
    assert!(lab
        .send::<Vote>(0, &t, Step::Seal { commits: duplicate })
        .is_none());
    let votes = lab.votes(&t, &c);
    let mut forged = votes.clone();
    forged[0].signature = votes[1].signature.clone();
    assert!(lab
        .send::<Proof>(0, &t, Step::Derive { votes: forged })
        .is_none());
    let proofs = lab.proofs(&t, &votes);
    for bad in [proofs[0..2].to_vec(), vec![proofs[0].clone(); 3]] {
        assert!(lab
            .send::<Slot>(0, &t, Step::Release { proofs: bad })
            .is_none());
    }
    let mut swapped = proofs.clone();
    swapped[0].signature = proofs[2].signature.clone();
    assert!(lab
        .send::<Slot>(1, &t, Step::Release { proofs: swapped })
        .is_none());
    let h = &lab.hosts[0];
    let mut state: Value =
        serde_json::from_slice(&h.dir.read("epoch-round.json", MAX).unwrap()).unwrap();
    state["cached"]["slot"]["epoch_psk"] = json!(STANDARD.encode([1u8; 32]));
    h.write("epoch-round.json", &pack(&state).unwrap());
    assert!(lab.send::<Slot>(0, &t, Step::Release { proofs }).is_none());
    assert!(lab.hosts.iter().all(|h| h.dir.epoch(t.day).is_err()));
}

#[tokio::test]
async fn crash_after_vote_requires_an_authorized_higher_revision() {
    let mut lab = Lab::new();
    let t = lab.ticket();
    let c = lab.commits(&t);
    lab.votes(&t, &c);
    lab.hosts[0].restart();
    assert!(lab.send::<Commit>(0, &t, Step::Commit).is_none());
    lab.advance_revision();
    let next = lab.ticket();
    let commits = lab.commits(&next);
    let votes = lab.votes(&next, &commits);
    let proofs = lab.proofs(&next, &votes);
    lab.finish(&next, proofs);
    let h = &lab.hosts[0];
    let path = h.path.path().join(format!("epoch-{}.json", t.day));
    fs::remove_file(path).unwrap();
    assert!(lab.send::<Commit>(0, &next, Step::Commit).is_none());
    lab.policy["revision"] = json!(1);
    lab.hosts[1].write(POLICY, &pack(&lab.policy).unwrap());
    assert!(lab.send::<Commit>(1, &t, Step::Commit).is_none());
}

#[tokio::test]
async fn publisher_waits_for_overlapping_authorization_before_pinning_a_time() {
    let mut lab = Lab::new();
    let t = lab.ticket();
    let mut late = lab.policy.clone();
    late["valid_from"] = json!(lab.now.timestamp() + 3);
    lab.hosts[2].write(POLICY, &pack(&late).unwrap());
    assert!(lab.send::<Window>(2, &t, Step::Probe).is_none());
    let base = lab.now;
    let windows: Vec<Window> = [7, 5, 4]
        .into_iter()
        .enumerate()
        .map(|(i, lag)| {
            lab.now = base + chrono::Duration::seconds(lag);
            lab.send(i, &t, Step::Probe).unwrap()
        })
        .collect();
    assert!(lab
        .hosts
        .iter()
        .all(|h| !h.path.path().join("epoch-round.json").exists()));
    lab.now = base + chrono::Duration::seconds(7);
    let auth = Approved::load(&lab.hosts[0].dir, lab.now).unwrap();
    let shared = auth.common_time(&windows, 0).unwrap();
    assert_eq!(shared.issued_at, base.timestamp() + 4);
    assert_eq!(lab.commits(&shared).len(), 3);
    assert!(auth.common_time(&windows[..2], 0).is_none());
}

#[tokio::test]
async fn same_day_preflight_waits_for_previous_vote_even_after_restart() {
    for published in [false, true] {
        let mut lab = Lab::new();
        lab.now += chrono::Duration::seconds(120);
        let previous = lab.ticket();
        let c = lab.commits(&previous);
        let votes = lab.votes(&previous, &c);
        if published {
            let proofs = lab.proofs(&previous, &votes);
            lab.finish(&previous, proofs);
        }
        let old = lab
            .hosts
            .iter()
            .map(|h| digest(&h.dir.read("epoch-round.json", MAX).unwrap()))
            .collect::<Vec<_>>();
        for h in &mut lab.hosts {
            h.restart();
        }
        lab.advance_revision();
        let next = lab.ticket();
        let base = lab.now;
        lab.now = base - chrono::Duration::seconds(2);
        assert!(lab.send::<Window>(2, &next, Step::Probe).is_none());
        lab.now = base + chrono::Duration::seconds(1);
        let auth = Approved::load(&lab.hosts[0].dir, lab.now).unwrap();
        let windows = (0..3)
            .map(|i| lab.send::<Window>(i, &next, Step::Probe).unwrap())
            .collect::<Vec<_>>();
        for (h, expected) in lab.hosts.iter().zip(old) {
            assert_eq!(
                digest(&h.dir.read("epoch-round.json", MAX).unwrap()),
                expected
            );
        }
        let candidate = auth.common_time(&windows, 0).unwrap();
        let c = lab.commits(&candidate);
        let v = lab.votes(&candidate, &c);
        let proofs = lab.proofs(&candidate, &v);
        lab.finish(&candidate, proofs);
    }
}

#[tokio::test]
async fn common_time_respects_a_retained_ticket_on_any_one_host() {
    for publisher_only in [true, false] {
        let mut lab = Lab::new();
        lab.now += chrono::Duration::seconds(120);
        let base = lab.now;
        let prior = lab.ticket();
        let path = TempDir::new().unwrap();
        fs::set_permissions(path.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let dir = Directory::open(path.path()).unwrap();
        private(&path, POLICY, &pack(&lab.policy).unwrap());
        let policy = Approved::load(&dir, base).unwrap();
        // The previous attempt stopped after the publisher pinned its
        // ticket or after just the first signer received the proposal.
        if publisher_only {
            Journal::load(&dir, &policy, None, None)
                .unwrap()
                .save(&dir)
                .unwrap();
        } else {
            lab.send::<Commit>(0, &prior, Step::Commit).unwrap();
            lab.hosts[0].restart();
        }
        lab.advance_revision();
        private(&path, POLICY, &pack(&lab.policy).unwrap());
        lab.now = base + chrono::Duration::seconds(1);
        let auth = Approved::load(&dir, lab.now).unwrap();
        let journal = Journal::load(&dir, &auth, None, None).unwrap();
        let floor = journal.proposal_floor().unwrap();
        let next = lab.ticket();
        let mut windows = Vec::new();
        for (i, offset) in [1, 1, -2].into_iter().enumerate() {
            lab.now = base + chrono::Duration::seconds(offset);
            windows.push(lab.send::<Window>(i, &next, Step::Probe).unwrap());
        }
        assert!(auth.common_time(&windows, floor).is_none());
        lab.now = base;
        windows[2] = lab.send(2, &next, Step::Probe).unwrap();
        let recovered = auth.common_time(&windows, floor).unwrap();
        assert_eq!(recovered.issued_at, prior.issued_at);
        assert_eq!(lab.commits(&recovered).len(), 3);
    }
}

#[tokio::test]
async fn explicit_shared_directory_never_uses_an_inline_schedule() {
    let lab = Lab::new();
    let reader = TempDir::new().unwrap();
    fs::set_permissions(reader.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let dir = Directory::open_with_daily(reader.path(), Some(lab.hosts[0].path.path())).unwrap();
    assert!(crate::service::epoch::read(&dir, br#"{"epoch":{}}"#, lab.now).is_err());
    assert!(crate::service::epoch::read(&dir, br#"{"epoch_source":null}"#, lab.now).is_err());
}
