use super::*;
use crate::quorum::{
    EpochPskRolloverOutput, PskRolloverOrchestrator, SupernodeSigner, WitnessQuorumCoordinator,
};
use monarr_swarm_crypto::{
    generate_x25519_pubkey_b64,
    genesis::{GenesisSupernode, SwarmGenesis},
    SigEnvelope,
};

pub(crate) struct Lab {
    pub(super) key: SecretString,
    pub(super) cert: SwarmMemberCert,
    authority: WitnessQuorumCoordinator,
    root: SwarmSigningKey,
    pub(super) genesis: SigEnvelope<SwarmGenesis>,
    pub(super) signers: Vec<SupernodeSigner>,
}

impl Lab {
    pub(super) fn new(now: DateTime<Utc>) -> Self {
        Self::for_member(now, None)
    }

    pub(crate) fn for_member(now: DateTime<Utc>, external: Option<&str>) -> Self {
        Self::for_count(now, external, 4)
    }
    fn for_count(now: DateTime<Utc>, external: Option<&str>, count: usize) -> Self {
        let start =
            DateTime::from_timestamp((now.timestamp().div_euclid(86400) - 2) * 86400, 0).unwrap();
        let node = SwarmSigningKey::generate().unwrap();
        let root = SwarmSigningKey::generate().unwrap();
        let mut signers = vec![];
        let mut seeds = vec![];
        for _ in 0..count {
            let key = SwarmSigningKey::generate().unwrap();
            let seed = GenesisSupernode {
                cert_id: Uuid::new_v4(),
                ed25519_pubkey_b64: key.public_key_b64(),
                x25519_pubkey_b64: generate_x25519_pubkey_b64().unwrap(),
                capmail_commitment: "ab".repeat(32),
                invite_quota: 1,
            };
            let cert = SwarmSupernodeCert::new_uniform(
                seed.cert_id,
                seed.ed25519_pubkey_b64.clone(),
                seed.x25519_pubkey_b64.clone(),
                seed.capmail_commitment.clone(),
                seed.invite_quota,
                start,
            );
            signers.push(SupernodeSigner { cert, key });
            seeds.push(seed);
        }
        let anchor = seeds[0].cert_id;
        let g = SwarmGenesis::new(root.public_key_b64(), "dd".repeat(32), start, seeds, vec![])
            .unwrap();
        let swarm = g.swarm_id_hex().unwrap();
        let mut cert = SwarmMemberCert {
            cert_id: Uuid::new_v4(),
            tree_depth: 1,
            cluster_anchor_cert_id: anchor,
            parent_id: anchor,
            lineage_path: vec![anchor],
            member_ed25519_pubkey_b64: external
                .map(str::to_owned)
                .unwrap_or_else(|| node.public_key_b64()),
            capmail_commitment: "cd".repeat(32),
            can_invite: false,
            invite_quota: 0,
            issued_at: start,
            expires_at: start + Duration::days(30),
            witness_sigs: vec![],
        };
        let witnesses: Vec<_> = signers[1..count - 1]
            .iter()
            .map(|s| (s.key.clone(), s.cert.clone()))
            .collect();
        cert.sign_witnesses(&swarm, &witnesses).unwrap();
        Self {
            key: SecretString::new(STANDARD.encode(node.pkcs8_der())),
            cert,
            authority: WitnessQuorumCoordinator::new(
                swarm,
                signers.iter().map(|s| s.cert.clone()).collect(),
            )
            .unwrap(),
            genesis: g.sign_genesis(&root).unwrap(),
            root,
            signers,
        }
    }

    pub(crate) fn epoch(&self, now: DateTime<Utc>, rev: u32) -> EpochPskRolloverOutput {
        self.subset_epoch(now, rev, self.signers.len())
    }
    pub(super) fn checkpoint(
        &self,
        generation: u64,
        issued_at: DateTime<Utc>,
        count: usize,
    ) -> governance::Checkpoint {
        use monarr_swarm_crypto::governance::{GovernanceEpochCheckpoint, DOMAIN_GOV_CHECKPOINT};
        let cp = GovernanceEpochCheckpoint {
            generation,
            issued_at,
            epoch_month: issued_at.format("%Y-%m").to_string(),
            active_root_pubkey_b64: self.root.public_key_b64(),
            active_supernode_cert_ids: self.signers[..count]
                .iter()
                .map(|s| s.cert.cert_id)
                .collect(),
            min_alg: AlgId::Ed25519V1,
            min_protocol_version: "1.0.0".into(),
            previous_min_protocol_version: None,
            announced_utc: None,
            sunset_utc: None,
            urgent_cve: false,
            urgent_cve_cosigs: vec![],
            trusted_zk_relay_domains: vec![],
        };
        SigEnvelope::sign(
            &self.root,
            DOMAIN_GOV_CHECKPOINT,
            self.authority.swarm_id_hex(),
            cp,
        )
        .unwrap()
    }
    fn subset_epoch(&self, now: DateTime<Utc>, rev: u32, count: usize) -> EpochPskRolloverOutput {
        let roster: Vec<_> = self.signers[..count]
            .iter()
            .map(|s| s.cert.clone())
            .collect();
        PskRolloverOrchestrator::new(self.authority.swarm_id_hex())
            .unwrap()
            .execute_rollover(
                now.timestamp().div_euclid(86400) as u64,
                rev,
                &roster,
                &self.signers[..count],
                &BTreeSet::new(),
                now,
            )
            .unwrap()
    }

    pub(crate) fn grant(&self, now: DateTime<Utc>, epoch: &EpochPskRolloverOutput) -> Value {
        self.timed_grant(now, epoch, None)
    }

    pub(crate) fn timed_grant(
        &self,
        now: DateTime<Utc>,
        epoch: &EpochPskRolloverOutput,
        ttl: Option<i64>,
    ) -> Value {
        let swarm = self.authority.swarm_id_hex();
        let signers = &self.signers[1..self.signers.len() - 1];
        let issue = self
            .authority
            .issue_lease(
                self.cert.cert_id,
                self.cert.cluster_anchor_cert_id,
                Some(self.cert.parent_id),
                StandingState::Active,
                epoch.day,
                epoch.rev,
                None,
                ttl,
                &signers.iter().collect::<Vec<_>>(),
                now,
            )
            .unwrap();
        let signed = renewal_signing_bytes(&issue.lease, &epoch.summary, &epoch.psk).unwrap();
        let key_signatures: Vec<_> = signers
            .iter()
            .map(|s| WitnessSignature {
                signer_cert_id: s.cert.cert_id,
                alg: AlgId::Ed25519V1,
                signature_b64: s.key.sign_b64(&signed),
            })
            .collect();
        let attestations:Vec<_> = signers.iter().map(|s|SigEnvelope::sign(
            &s.key,"monarr.swarm.subnet_attestation.v1",swarm,
            json!({"lease_id":issue.lease.lease_id,"member_cert_id":self.cert.cert_id,"subnet":{"V4":[8,8,8]}})
        ).unwrap()).collect();
        json!({"swarm_id":swarm,"membership":{"genesis":self.genesis,"certificate":self.cert,
            "subnet_attestations":attestations},"lease":issue.token,"epoch":epoch.summary,
            "epoch_psk":STANDARD.encode(*epoch.psk),"key_signatures":key_signatures})
    }

    pub(super) async fn pin(&self, db: &SwarmDb, now: DateTime<Utc>) {
        let before = now - Duration::hours(8);
        let old = self.grant(before, &self.epoch(before, 0));
        pin_old(db, &old, &self.key).await;
    }
}

pub(crate) async fn pin_old(db: &SwarmDb, old: &Value, key: &SecretString) {
    let token = old["lease"].as_str().unwrap();
    let issued = SwarmStandingLease::decode(token).unwrap().issued_at;
    db.install_lease(old, token, Some(key), issued, false)
        .await
        .unwrap();
}

pub(crate) async fn enrolled(db: &SwarmDb) -> (SecretString, Value) {
    let node = SwarmSigningKey::generate().unwrap();
    let key = SecretString::new(STANDARD.encode(node.pkcs8_der()));
    let (old, pending) = lab_grants(&node.public_key_b64());
    pin_old(db, &old, &key).await;
    (key, pending)
}

// The receiver generates and retains the private member key. The issuer
// signs only the supplied public key, and returns test grants, never signers.
#[cfg(unix)]
pub(crate) fn scheduled_grants(pk: &str) -> (Value, Value, Value) {
    let lab = Lab::for_member(Utc::now(), Some(pk));
    let now = Utc::now();
    let old = now - Duration::hours(8);
    let midnight = now.date_naive().and_hms_opt(0, 0, 0).unwrap().and_utc();
    let start = (now - Duration::seconds(90)).max(midnight);
    let ttl = 2 * ((now - start).num_seconds() + 24);
    (
        lab.grant(old, &lab.epoch(old, 0)),
        lab.timed_grant(start, &lab.epoch(start, 0), Some(ttl)),
        lab.grant(now, &lab.epoch(now, 1)),
    )
}

pub(crate) fn lab_grants(node_pubkey_b64: &str) -> (Value, Value) {
    let now = Utc::now();
    let before = now - Duration::hours(8);
    let lab = Lab::for_member(now, Some(node_pubkey_b64));
    (
        lab.grant(before, &lab.epoch(before, 0)),
        lab.grant(now, &lab.epoch(now, 0)),
    )
}

#[test]
fn operator_verifies_exact_signed_request_identity_freshness_and_shape() {
    let key = SwarmSigningKey::generate().unwrap();
    let now = DateTime::from_timestamp(21000 * 86400 + 120, 0).unwrap();
    let member = Uuid::new_v4().to_string();
    let swarm = "ab".repeat(32);
    let nonce = Uuid::new_v4();
    let payload = json!({
        "domain":"monarr.swarm.renewal.request.v1","swarm_id":swarm,"member_id":member,
        "previous_lease_id":Uuid::new_v4(),"governance_generation":7,
        "epoch_day":21000,"issued_at":now.timestamp(),"nonce":nonce
    });
    let sign = |p: &Value| json!({"payload":p,"signature":key.sign_b64(&canonical_json_bytes(p).unwrap())});
    let verify =
        |r: &Value, t| verify_renewal_request(r, &key.public_key_b64(), &swarm, &member, 7, t);
    let request = sign(&payload);
    assert_eq!(verify(&request, now).unwrap(), nonce);
    let poll = |r: &Value, generation| {
        verify_governance_request(r, &key.public_key_b64(), &swarm, &member, generation, now)
    };
    assert!(poll(&request, 7).is_err());
    let mut probe = payload.clone();
    probe["domain"] = json!(POLL_DOMAIN);
    let signed = sign(&probe);
    assert!(verify(&signed, now).is_err());
    assert_eq!(poll(&signed, 7).unwrap(), nonce);
    assert_eq!(poll(&signed, 8).unwrap(), nonce);
    assert!(poll(&signed, 6).is_err());
    for secs in [-60, 60] {
        assert_eq!(
            verify(&request, now + Duration::seconds(secs)).unwrap(),
            nonce
        );
    }
    for secs in [-61, 61] {
        assert!(verify(&request, now + Duration::seconds(secs)).is_err());
    }
    let mut no_previous = payload.clone();
    no_previous["previous_lease_id"] = Value::Null;
    assert_eq!(verify(&sign(&no_previous), now).unwrap(), nonce);
    no_previous
        .as_object_mut()
        .unwrap()
        .remove("previous_lease_id");
    no_previous["extra"] = Value::Null;
    assert!(verify(&sign(&no_previous), now).is_err());
    let mut bad = request.clone();
    bad["payload"]["nonce"] = json!(Uuid::new_v4());
    assert!(verify(&bad, now).is_err());
    let mut bad = request.clone();
    bad["extra"] = json!(true);
    assert!(verify(&bad, now).is_err());
    for (field, val) in [
        ("domain", json!("unknown")),
        ("extra", json!(true)),
        ("nonce", json!(Uuid::nil())),
        ("nonce", json!("01234567-89ab-4cde-0fab-0123456789ab")),
        ("epoch_day", json!(20999)),
        ("governance_generation", json!(8)),
        ("member_id", json!(Uuid::new_v4())),
        ("swarm_id", json!("cd".repeat(32))),
        ("previous_lease_id", json!("invalid")),
        ("issued_at", json!(i64::MIN)),
    ] {
        let mut bad = payload.clone();
        bad[field] = val;
        assert!(verify(&sign(&bad), now).is_err(), "{field}");
    }
    let other = SwarmSigningKey::generate().unwrap();
    assert!(
        verify_renewal_request(&request, &other.public_key_b64(), &swarm, &member, 7, now).is_err()
    );
    let mut crossed = payload;
    crossed["issued_at"] = json!(21000 * 86_400 - 1);
    assert!(verify(
        &sign(&crossed),
        DateTime::from_timestamp(21000 * 86_400, 0).unwrap()
    )
    .is_err());
}

#[tokio::test]
async fn stale_member_recovers_and_revoked_witness_prevents_exact_retry() {
    let tmp = tempfile::tempdir().unwrap();
    let db = SwarmDb::open(&tmp.path().join("swarm.db")).unwrap();
    let (key, body) = enrolled(&db).await;
    let now = Utc::now();
    assert!(db.install_renewal(&body, &key, now, true).await.is_ok());
    db.call_conn(|c| {
        assert_eq!(
            c.query_row("SELECT count(*) FROM swarm_operational_epochs", [], |r| {
                r.get::<_, usize>(0)
            })
            .unwrap(),
            0
        );
        Ok(())
    })
    .await
    .unwrap();
    let result = db.install_renewal(&body, &key, now, false).await.unwrap();
    assert_eq!(
        db.install_renewal(&body, &key, now, false).await.unwrap(),
        result
    );
    let id = body["key_signatures"][0]["signer_cert_id"]
        .as_str()
        .unwrap()
        .to_string();
    let psk = STANDARD
        .decode(body["epoch_psk"].as_str().unwrap())
        .unwrap();
    let raw = body["lease"].as_str().unwrap().to_string();
    db.call_conn(move|c| {
        let (token,binding,active):(String,String,usize)=c.query_row(
            "SELECT raw_token,json_extract(capabilities_json,'$.renewal.key_digest'),count(*) FROM swarm_standing_leases WHERE revoked_at IS NULL",[],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))
        ).unwrap();
        assert_eq!((token,binding,active),(digest(raw.as_bytes()),digest(&psk),1));
        c.execute("INSERT INTO swarm_revocation_deltas(seq,target_kind,target_id,action,reason_code,evidence_hash,quorum_sigs_json,created_at)
            VALUES(1,'supernode',?1,'revoke','test','hash','[]',datetime('now'))", [id]).unwrap();
        Ok(())
    }).await.unwrap();
    assert!(db.install_renewal(&body, &key, now, false).await.is_err());
}

#[tokio::test]
async fn renewal_rejects_wrong_keys_identity_and_unsigned_or_duplicate_proofs() {
    let tmp = tempfile::tempdir().unwrap();
    let db = SwarmDb::open(&tmp.path().join("swarm.db")).unwrap();
    let (key, body) = enrolled(&db).await;
    let now = Utc::now();
    let other_db = SwarmDb::open(&tmp.path().join("other.db")).unwrap();
    assert!(other_db
        .install_renewal(&body, &key, now, false)
        .await
        .is_err());
    let other = Lab::new(now);
    assert!(db
        .install_renewal(
            &other.grant(now, &other.epoch(now, 0)),
            &other.key,
            now,
            false
        )
        .await
        .is_err());
    assert!(db
        .install_renewal(&body, &other.key, now, false)
        .await
        .is_err());
    for (pointer, value) in [
        ("/epoch_psk", json!(STANDARD.encode([1; 32]))),
        ("/epoch/quorum_sigs", json!([])),
        ("/epoch/rev", json!(1)),
        ("/key_signatures/1", body["key_signatures"][0].clone()),
        ("/key_signatures/0/signature_b64", json!("invalid")),
        ("/membership/subnet_attestations", json!([])),
    ] {
        let mut bad = body.clone();
        *bad.pointer_mut(pointer).unwrap() = value;
        assert!(
            db.install_renewal(&bad, &key, now, false).await.is_err(),
            "{pointer}"
        );
    }
    assert!(db
        .install_renewal(&body, &key, now + Duration::days(1), false)
        .await
        .is_err());
    db.install_renewal(&body, &key, now, false).await.unwrap();
}

#[tokio::test]
async fn fresh_lease_cannot_restore_an_older_certificate_or_override_a_freeze() {
    let tmp = tempfile::tempdir().unwrap();
    let db = SwarmDb::open(&tmp.path().join("swarm.db")).unwrap();
    let now = DateTime::from_timestamp(21000 * 86400 + 60, 0).unwrap();
    let mut lab = Lab::new(now);
    lab.pin(&db, now).await;
    let epoch = lab.epoch(now, 0);
    let old = lab.grant(now + Duration::minutes(1), &epoch);
    lab.cert.issued_at = now - Duration::minutes(2);
    let witnesses: Vec<_> = lab.signers[1..3]
        .iter()
        .map(|s| (s.key.clone(), s.cert.clone()))
        .collect();
    lab.cert
        .sign_witnesses(lab.authority.swarm_id_hex(), &witnesses)
        .unwrap();
    let fresh = lab.grant(now, &epoch);
    db.install_renewal(&fresh, &lab.key, now, false)
        .await
        .unwrap();
    assert!(db
        .install_renewal(&old, &lab.key, now + Duration::minutes(1), false)
        .await
        .is_err());
    db.call_conn(|c| {
        c.execute("UPDATE swarm_controls SET cryo=1", []).unwrap();
        Ok(())
    })
    .await
    .unwrap();
    assert!(db
        .install_renewal(&fresh, &lab.key, now, false)
        .await
        .is_err());
}

#[tokio::test]
async fn reward_history_is_atomic_with_renewal_and_stops_at_a_subnet_change() {
    use crate::rewards::Member;
    let now = DateTime::from_timestamp(Utc::now().timestamp(), 0).unwrap();
    let before = now - Duration::minutes(10);
    let lab = Lab::new(now);
    let first = lab.grant(before, &lab.epoch(before, 0));
    let successor = lab.grant(now, &lab.epoch(now, 0));
    let lease_id = |grant: &Value| {
        SwarmStandingLease::decode(grant["lease"].as_str().unwrap())
            .unwrap()
            .lease_id
            .to_string()
    };
    let member = Member {
        swarm_id: lab.authority.swarm_id_hex().to_string(),
        member_id: lab.cert.cert_id.to_string(),
        member_key: lab.cert.member_ed25519_pubkey_b64.clone(),
        profile_id: SwarmSigningKey::generate().unwrap().public_key_b64(),
        issuer_key: lab.signers[3].cert.ed25519_pubkey_b64.clone(),
        lease_id: lease_id(&first),
    };
    let replacement = Member {
        lease_id: lease_id(&successor),
        ..member.clone()
    };
    for changed in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let db = SwarmDb::open(&tmp.path().join("swarm.db")).unwrap();
        pin_old(&db, &first, &lab.key).await;
        db.record_reward_session(&member).await.unwrap();
        let mut next = successor.clone();
        if changed {
            let subnet: Vec<_> =
                lab.signers[1..3]
                    .iter()
                    .map(|s| {
                        SigEnvelope::sign(
                &s.key, "monarr.swarm.subnet_attestation.v1", &member.swarm_id,
                json!({"lease_id":replacement.lease_id,"member_cert_id":lab.cert.cert_id,
                       "subnet":{"V4":[9,9,9]}})
            ).unwrap()
                    })
                    .collect();
            next["membership"]["subnet_attestations"] = json!(subnet);
        }
        db.install_renewal(&next, &lab.key, now, true)
            .await
            .unwrap();
        db.call_conn(|c| {
            c.execute_batch(
                "CREATE TRIGGER reject_successor BEFORE INSERT ON swarm_standing_leases
                 BEGIN SELECT RAISE(ABORT,'rollback membership and reward history'); END;",
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
        assert!(db
            .install_renewal(&next, &lab.key, now, false)
            .await
            .is_err());
        db.call_conn(|c| {
            c.execute_batch("DROP TRIGGER reject_successor").unwrap();
            let open: u32 = c
                .query_row(
                    "SELECT count(*) FROM swarm_rescue_sessions_v1
                JOIN swarm_standing_leases USING(lease_id)
                WHERE revoked_at IS NULL AND retired_at IS NULL AND successor IS NULL",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(open, 1);
            Ok(())
        })
        .await
        .unwrap();
        for _ in 0..2 {
            db.install_renewal(&next, &lab.key, now, false)
                .await
                .unwrap();
            db.record_reward_session(&replacement).await.unwrap();
        }
        assert!(db.record_reward_session(&member).await.is_err());
        db.call_conn(move |c| {
            let (total, linked): (u32, u32) = c
                .query_row(
                    "SELECT count(*),count(n.lease_id) FROM swarm_rescue_sessions_v1 s
                 JOIN swarm_standing_leases l USING(lease_id)
                 LEFT JOIN swarm_rescue_sessions_v1 n ON n.lease_id=s.successor
                    AND n.actor_hash=s.actor_hash AND s.retired_at=l.revoked_at",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(total, 2);
            assert_eq!(linked, u32::from(!changed));
            Ok(())
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn renewal_is_atomic_across_same_day_rotation_and_next_day() {
    let tmp = tempfile::tempdir().unwrap();
    let db = SwarmDb::open(&tmp.path().join("swarm.db")).unwrap();
    let now = DateTime::from_timestamp(21000 * 86400 + 60, 0).unwrap();
    let lab = Lab::new(now);
    lab.pin(&db, now).await;
    let e = lab.epoch(now, 0);
    let one = lab.grant(now, &e);
    db.install_renewal(&one, &lab.key, now, false)
        .await
        .unwrap();
    let then = now + Duration::hours(3);
    let retry = lab.grant(then, &e);
    db.install_renewal(&retry, &lab.key, then, false)
        .await
        .unwrap();
    assert!(db
        .install_renewal(&one, &lab.key, then, false)
        .await
        .is_err());
    let later = then + Duration::seconds(2);
    let conflict = lab.grant(later, &lab.epoch(later, 0));
    assert!(db
        .install_renewal(&conflict, &lab.key, later, false)
        .await
        .is_err());
    let mut rotated = lab.epoch(later, 1);
    let valid = lab.grant(later, &rotated);
    rotated.psk = e.psk;
    let reused = lab.grant(later, &rotated);
    assert!(db
        .install_renewal(&reused, &lab.key, later, false)
        .await
        .is_err());
    db.call_conn(|c| {
        c.execute_batch(
            "CREATE TRIGGER reject_lease BEFORE INSERT ON swarm_standing_leases
            BEGIN SELECT RAISE(ABORT,'forced rollback'); END;",
        )
        .unwrap();
        Ok(())
    })
    .await
    .unwrap();
    assert!(db
        .install_renewal(&valid, &lab.key, later, false)
        .await
        .is_err());
    db.install_renewal(&retry, &lab.key, later, false)
        .await
        .unwrap();
    db.call_conn(|c| {
        c.execute_batch("DROP TRIGGER reject_lease").unwrap();
        Ok(())
    })
    .await
    .unwrap();
    db.install_renewal(&valid, &lab.key, later, false)
        .await
        .unwrap();
    let after = later + Duration::minutes(1);
    let downgrade = lab.grant(after, &lab.epoch(after, 0));
    assert!(db
        .install_renewal(&downgrade, &lab.key, after, false)
        .await
        .is_err());
    let tomorrow = after + Duration::days(1);
    let daily = lab.grant(tomorrow, &lab.epoch(tomorrow, 0));
    db.install_renewal(&daily, &lab.key, tomorrow, false)
        .await
        .unwrap();
    db.call_conn(|c| {
        let count:i64=c.query_row("SELECT COUNT(*) FROM swarm_operational_epochs WHERE
            unixepoch(expires_at)-unixepoch(starts_at)=86400 AND unixepoch(starts_at)=epoch_day*86400", [], |r|r.get(0)).unwrap();
        assert_eq!(count,2);
        Ok(())
    }).await.unwrap();
}

// Synthetic setup only. Two independent member keys share a signed epoch
// and roster. No live lease is prepared. The witness processes must sign it.
#[cfg(unix)]
pub(crate) struct TwoMembers {
    pub old: [Value; 2],
    pub yesterday: Option<[Value; 2]>,
    pub policies: [[Value; 2]; 2],
    pub next_revision: Option<Value>,
    pub signers: Vec<SupernodeSigner>,
}

#[cfg(unix)]
pub(crate) fn two_members(
    first: &str,
    second: &str,
    governance: bool,
    utc_rollover: bool,
) -> TwoMembers {
    assert_ne!(first, second);
    assert!(!(governance && utc_rollover));
    let now = DateTime::from_timestamp(Utc::now().timestamp(), 0).unwrap();
    let count = if governance { 5 } else { 4 };
    let mut lab = Lab::for_count(now, Some(first), count);
    // Both historical leases have expired even at 00:00 UTC. Keep yesterday's
    // final revision above today's so a revision-only comparison cannot pass.
    let midnight = now.date_naive().and_hms_opt(0, 0, 0).unwrap().and_utc();
    let prior = midnight - Duration::hours(8);
    let yesterday = utc_rollover.then(|| lab.epoch(prior, 7));
    let before = if utc_rollover {
        prior - Duration::hours(8)
    } else {
        now - Duration::hours(8)
    };
    let expired = lab.epoch(before, 0);
    let current = lab.epoch(now, 0);
    let switch = now + Duration::seconds(if governance { 8 } else { 0 });
    let rotated = lab.subset_epoch(switch, 1, 4);
    // A separate operator-approved revision for the already reduced roster.
    // Neither member receives this file, only fresh quorum responses.
    let next_revision = governance.then(|| {
        let next = lab.subset_epoch(switch + Duration::seconds(1), 2, 4);
        json!({"epoch":next.summary,"epoch_psk":STANDARD.encode(*next.psk)})
    });
    let history = if governance {
        vec![
            lab.checkpoint(1, now - Duration::seconds(1), 5),
            lab.checkpoint(2, switch, 4),
        ]
    } else {
        vec![]
    };
    let policies = |l: &Lab, subnet: u8| {
        let policy = |epoch: &EpochPskRolloverOutput, seconds: i64| {
            let generation = if governance {
                epoch.rev as usize + 1
            } else {
                0
            };
            json!({
                "swarm_id":l.authority.swarm_id_hex(),"genesis":l.genesis,
                "governance_generation":generation,"governance":history[..generation],"certificate":l.cert,"subnet":{"V4":[8,8,subnet]},
                "valid_from":now.timestamp()-120,"valid_until":now.timestamp()+28800,
                "epoch":epoch.summary,"epoch_psk":STANDARD.encode(*epoch.psk),"lease_seconds":seconds
            })
        };
        [
            policy(&current, if governance { 21600 } else { 52 }),
            policy(&rotated, 21600),
        ]
    };
    let signers: Vec<_> = lab.signers[1..count - 1]
        .iter()
        .map(|s| (s.key.clone(), s.cert.clone()))
        .collect();
    let bind_mailbox = |lab: &mut Lab, index: usize| {
        lab.cert.capmail_commitment =
            blake3::hash(format!("member{index}@mail.example.test").as_bytes())
                .to_hex()
                .to_string();
        lab.cert
            .sign_witnesses(lab.authority.swarm_id_hex(), &signers)
            .unwrap();
    };
    bind_mailbox(&mut lab, 0);
    let old_a = lab.grant(before, &expired);
    let prior_a = yesterday.as_ref().map(|e| lab.grant(prior, e));
    let policy_a = policies(&lab, 8);
    lab.cert.cert_id = Uuid::new_v4();
    lab.cert.member_ed25519_pubkey_b64 = second.to_owned();
    bind_mailbox(&mut lab, 1);
    let old_b = lab.grant(before, &expired);
    let prior_b = yesterday.as_ref().map(|e| lab.grant(prior, e));
    let policy_b = policies(&lab, 4);
    TwoMembers {
        old: [old_a, old_b],
        yesterday: prior_a.zip(prior_b).map(|(a, b)| [a, b]),
        policies: [policy_a, policy_b],
        next_revision,
        signers: lab.signers,
    }
}
