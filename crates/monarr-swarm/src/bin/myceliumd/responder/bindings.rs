//! An operator's broker approval identifies the bytes. A signed local
//! receipt ties each real file to the assigned reward profile.
use crate::{
    auth::Member,
    control::valid_id,
    journal::{Journal, Result},
};
use monarr_swarm::peer_transport::ApprovedSeed;
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Mutex,
};

const HELD: &str = "rescue_binding_held";

pub(super) struct Verified<'a> {
    journal: &'a Mutex<Journal>,
    actor: &'a Member,
    seed: ApprovedSeed,
    checked: AtomicU64,
}

fn verify(journal: &Journal, actor: &Member, seed: &ApprovedSeed) -> Result<()> {
    if journal.profile() != actor.profile_id
        || seed.files.is_empty()
        || !journal.check_pin("storage", &seed.pool_id)?
    {
        return Err(HELD);
    }
    let mut paired = None;
    for file in &seed.files {
        let id = file
            .owner
            .strip_prefix("mycelium:")
            .filter(|id| valid_id(id))
            .ok_or(HELD)?;
        let entry = journal.load(id)?.ok_or(HELD)?;
        let manifest = entry.active()?;
        if entry.pool != seed.pool_id
            || entry.digest != file.sha256
            || entry.size != file.size
            || entry.offset != file.size
            || manifest.public_key != actor.profile_id
            || manifest.id != id
            || manifest.object_id != file.object_id
            || manifest.sha256 != file.sha256
            || manifest.pieces_root != file.pieces_root
            || manifest.size != file.size
        {
            return Err(HELD);
        }
        manifest.verify()?;
        // A profile may outlive its member. Paired files follow the original
        // authenticated recipient across lease renewals. A legacy receipt
        // without that context must never fall back to a local binding.
        if entry.paired_source() || entry.paired.is_some() {
            let (context, signer) = entry.paired_receipt().ok_or(HELD)?;
            // The journal pins one incoming relationship for the entire
            // profile. Verify the three signatures once per pass.
            if let Some((prior, peer)) = &paired {
                if prior != context || peer != signer {
                    return Err(HELD);
                }
            } else {
                let (_, _, _, isolated): (&str, &str, &str, bool) =
                    serde_json::from_str(&context.tls).map_err(|_| HELD)?;
                if isolated
                    || context.recipient != actor.transport_subject()
                    || !journal.check_pin("recipient", &context.recipient)?
                    || !journal.check_pin("tls", &context.tls)?
                    || !journal.check_pin("peer", signer)?
                {
                    return Err(HELD);
                }
                paired = Some((context.clone(), signer.to_owned()));
            }
        }
    }
    Ok(())
}

impl<'a> Verified<'a> {
    pub(super) fn new(
        journal: &'a Mutex<Journal>,
        actor: &'a Member,
        seed: ApprovedSeed,
    ) -> Result<Self> {
        let db = journal.lock().map_err(|_| HELD)?;
        verify(&db, actor, &seed).map_err(|_| HELD)?;
        Ok(Self {
            journal,
            actor,
            seed,
            checked: AtomicU64::new(db.changes()),
        })
    }

    // Releasing a slot writes the journal before contacting storage. Check
    // its generation under the same lock on every proof boundary, avoiding
    // repeated signature work on an unchanged season during network waits.
    pub(super) fn current(&self) -> bool {
        let Ok(db) = self.journal.lock() else {
            return false;
        };
        let latest = db.changes();
        if self.checked.load(Ordering::Relaxed) != latest {
            if verify(&db, self.actor, &self.seed).is_err() {
                return false;
            }
            self.checked.store(latest, Ordering::Relaxed);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::{Entry, Manifest, Phase, ReceiveContext};
    use monarr_storage::payload::Object;
    use monarr_swarm::peer_transport::ApprovedSeedFile;
    use monarr_swarm_crypto::SwarmSigningKey;
    use serde_json::json;

    fn key() -> String {
        SwarmSigningKey::generate().unwrap().public_key_b64()
    }

    fn member(db: &Journal) -> Member {
        Member {
            profile_id: db.profile(),
            swarm_id: "01".repeat(32),
            member_id: uuid::Uuid::new_v4().to_string(),
            lease_id: uuid::Uuid::new_v4().to_string(),
            issuer_key: key(),
            member_key: key(),
        }
    }

    fn object(n: u8) -> Object {
        Object {
            object_id: format!("{n:032x}"),
            sha256: format!("{n:064x}"),
            pieces_root: format!("{:064x}", n + 4),
            size: 8192,
            device: 1,
            inode: n.into(),
            bindings: 1,
        }
    }

    fn finish(db: &Journal, mut entry: Entry, obj: Object) -> ApprovedSeedFile {
        db.complete(&mut entry, &obj).unwrap();
        ApprovedSeedFile {
            owner: entry.owner(),
            object_id: obj.object_id,
            sha256: obj.sha256,
            pieces_root: obj.pieces_root,
            size: obj.size,
        }
    }

    fn bind(db: &Journal, n: u8) -> ApprovedSeedFile {
        let obj = object(n);
        let entry = db
            .begin(
                "pool".into(),
                obj.sha256.clone(),
                format!("bind:{}", obj.object_id),
                0,
            )
            .unwrap();
        finish(db, entry, obj)
    }

    fn received(db: &Journal, actor: &Member, isolated: bool) -> ApprovedSeed {
        let tls = json!(["ab".repeat(32), "cd".repeat(32), key(), isolated]).to_string();
        db.pin("tls", &tls).unwrap();
        let signer = key();
        let mut files = vec![bind(db, 1)];
        for n in 2..=3 {
            let obj = object(n);
            let incoming = Manifest {
                id: format!("{n:032x}"),
                object_id: String::new(),
                sha256: obj.sha256.clone(),
                pieces_root: obj.pieces_root.clone(),
                size: obj.size,
                public_key: signer.clone(),
                signature: String::new(),
                paired: Some(ReceiveContext {
                    recipient: actor.transport_subject(),
                    tls: tls.clone(),
                }),
            };
            if n == 2 && !isolated {
                // This episode was already local when its paired grant arrived.
                let approved = bind(db, n);
                let entry = db.begin_receive("pool".into(), &incoming).unwrap();
                db.record_reuse(&entry, &incoming, &obj).unwrap();
                files.push(approved);
            } else {
                let entry = db.begin_receive("pool".into(), &incoming).unwrap();
                files.push(finish(db, entry, obj));
            }
        }
        ApprovedSeed {
            pool_id: "pool".into(),
            files,
        }
    }

    fn pack(db: &Journal) -> ApprovedSeed {
        ApprovedSeed {
            pool_id: "pool".into(),
            files: (1..=3).map(|i| bind(db, i)).collect(),
        }
    }

    #[tokio::test]
    async fn paired_receipts_follow_the_recipient_across_lease_renewal_only() {
        let dir = tempfile::tempdir().unwrap();
        let db = Journal::open(dir.path()).unwrap();
        let mut actor = member(&db);
        let seed = received(&db, &actor, false);
        drop(db);
        let db = Journal::open(dir.path()).unwrap();
        assert!(verify(&db, &actor, &seed).is_ok());
        actor.lease_id = uuid::Uuid::new_v4().to_string();
        assert!(verify(&db, &actor, &seed).is_ok());
        for change in 0..4 {
            let mut other = actor.clone();
            match change {
                0 => other.issuer_key = key(),
                1 => other.swarm_id = "02".repeat(32),
                2 => other.member_id = uuid::Uuid::new_v4().to_string(),
                _ => other.member_key = key(),
            }
            assert!(verify(&db, &other, &seed).is_err());
        }
    }

    #[tokio::test]
    async fn isolated_receipt_is_held_even_if_it_names_the_right_recipient() {
        let dir = tempfile::tempdir().unwrap();
        let db = Journal::open(dir.path()).unwrap();
        let actor = member(&db);
        let seed = received(&db, &actor, true);
        assert!(verify(&db, &actor, &seed).is_err());
    }

    #[tokio::test]
    async fn proof_stops_when_any_paired_origin_or_pin_changes() {
        let dir = tempfile::tempdir().unwrap();
        let db = Journal::open(dir.path()).unwrap();
        let actor = member(&db);
        let seed = received(&db, &actor, false);
        let original = db
            .load(&db.binding_id(&seed.files[2].sha256))
            .unwrap()
            .unwrap();
        let journal = Mutex::new(db);
        let checked = Verified::new(&journal, &actor, seed).unwrap();
        for change in 0..6 {
            let mut entry = original.clone();
            match change {
                0 => entry.paired = None,
                1 => entry.paired.as_mut().unwrap().recipient = "03".repeat(32),
                2 => entry.paired.as_mut().unwrap().tls.clear(),
                3 => entry.source.push('0'),
                4 => {
                    entry.source = format!(
                        "peer:{}:paired:{}",
                        key(),
                        entry.active().unwrap().pieces_root
                    )
                }
                _ => entry.source = "bind:other".into(),
            }
            journal.lock().unwrap().save(&entry).unwrap();
            assert!(!checked.current());
            journal.lock().unwrap().save(&original).unwrap();
            assert!(checked.current());
        }
        for kind in ["recipient", "tls", "peer"] {
            let pin = match kind {
                "recipient" => &original.paired.as_ref().unwrap().recipient,
                "tls" => &original.paired.as_ref().unwrap().tls,
                _ => original.paired_receipt().unwrap().1,
            };
            journal
                .lock()
                .unwrap()
                .db
                .execute("DELETE FROM pins WHERE kind=?1", [kind])
                .unwrap();
            assert!(!checked.current());
            journal.lock().unwrap().pin(kind, pin).unwrap();
            assert!(checked.current());
        }
    }

    #[tokio::test]
    async fn another_profiles_signed_binding_for_the_same_bytes_is_held() {
        let local = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let db = Journal::open(local.path()).unwrap();
        let foreign = Journal::open(other.path()).unwrap();
        let actor = member(&db);
        let mut seed = pack(&db);
        assert!(verify(&db, &actor, &seed).is_ok());
        assert!(verify(&db, &member(&foreign), &seed).is_err());
        seed.files[0] = bind(&foreign, 1);
        assert!(matches!(
            Verified::new(&Mutex::new(db), &actor, seed),
            Err(HELD)
        ));
    }

    #[tokio::test]
    async fn every_receipt_must_match_the_approved_object() {
        let dir = tempfile::tempdir().unwrap();
        let db = Journal::open(dir.path()).unwrap();
        let actor = member(&db);
        let mut seed = pack(&db);
        seed.pool_id.push('x');
        assert!(verify(&db, &actor, &seed).is_err());
        seed.pool_id.pop();
        for change in 0..4 {
            match change {
                0 => seed.files[2].object_id = seed.files[0].object_id.clone(),
                1 => seed.files[2].sha256 = seed.files[0].sha256.clone(),
                2 => seed.files[2].pieces_root = seed.files[0].pieces_root.clone(),
                _ => seed.files[2].size += 1,
            }
            assert!(verify(&db, &actor, &seed).is_err());
            seed.files[2] = bind(&db, 3);
        }
        let mut entry = db
            .load(&db.binding_id(&seed.files[2].sha256))
            .unwrap()
            .unwrap();
        entry.manifest.as_mut().unwrap().signature.clear();
        db.save(&entry).unwrap();
        assert!(verify(&db, &actor, &seed).is_err());
    }

    #[tokio::test]
    async fn unrelated_bind_is_safe_but_releasing_any_episode_stops_a_proof() {
        let dir = tempfile::tempdir().unwrap();
        let db = Journal::open(dir.path()).unwrap();
        let actor = member(&db);
        let seed = pack(&db);
        let mut entry = db
            .load(&db.binding_id(&seed.files[0].sha256))
            .unwrap()
            .unwrap();
        let journal = Mutex::new(db);
        let checked = Verified::new(&journal, &actor, seed).unwrap();
        bind(&journal.lock().unwrap(), 4);
        assert!(checked.current());
        for phase in [Phase::Releasing, Phase::Detached] {
            entry.phase = phase;
            journal.lock().unwrap().save(&entry).unwrap();
            assert!(!checked.current());
        }
    }
}
