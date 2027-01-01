use super::*;
use crate::{
    renewal::tests::{pin_old, Lab},
    SwarmDb,
};
use monarr_core::SecretString;
use monarr_swarm_crypto::{
    certs::{StandingState, SwarmStandingLease},
    generate_x25519_pubkey_b64,
    genesis::GenesisSupernode,
    governance::DOMAIN_GOV_CHECKPOINT,
    AlgId, SwarmSigningKey,
};
use serde_json::{json, Value};
use uuid::Uuid;

struct Fixture {
    now: DateTime<Utc>,
    root: SwarmSigningKey,
    swarm: String,
    genesis: SigEnvelope<SwarmGenesis>,
    signers: Vec<(SwarmSigningKey, SwarmSupernodeCert)>,
    member: SecretString,
    application: Value,
    lease: SwarmStandingLease,
}

impl Fixture {
    fn new() -> Self {
        let now = DateTime::from_timestamp(21_000 * 86_400, 0).unwrap();
        let lab = Lab::new(now);
        let start = lab.genesis.payload.not_before_utc;
        let root = SwarmSigningKey::generate().unwrap();
        let mut seeds = lab.genesis.payload.supernodes;
        let mut signers: Vec<_> = lab.signers.into_iter().map(|s| (s.key, s.cert)).collect();
        // Two additional witnesses are retired in successive checkpoints.
        for _ in 0..2 {
            let key = SwarmSigningKey::generate().unwrap();
            let sn = SwarmSupernodeCert::new_uniform(
                Uuid::new_v4(),
                key.public_key_b64(),
                generate_x25519_pubkey_b64().unwrap(),
                "ab".repeat(32),
                1,
                start,
            );
            seeds.push(GenesisSupernode {
                cert_id: sn.cert_id,
                ed25519_pubkey_b64: sn.ed25519_pubkey_b64.clone(),
                x25519_pubkey_b64: sn.sn_x25519_pubkey_b64.clone(),
                capmail_commitment: sn.capmail_commitment.clone(),
                invite_quota: sn.invite_quota,
            });
            signers.push((key, sn));
        }
        let g = SwarmGenesis::new(root.public_key_b64(), "dd".repeat(32), start, seeds, vec![])
            .unwrap();
        let swarm = g.swarm_id_hex().unwrap();
        let genesis = g.sign_genesis(&root).unwrap();
        let mut cert = lab.cert;
        cert.witness_sigs.clear();
        cert.sign_witnesses(&swarm, &signers[1..4]).unwrap();
        let mut lease = SwarmStandingLease {
            proto_epoch: 1,
            alg: AlgId::Ed25519V1,
            swarm_id_hex: swarm.clone(),
            lease_id: Uuid::new_v4(),
            member_cert_id: cert.cert_id,
            cluster_anchor_cert_id: cert.cluster_anchor_cert_id,
            sponsor_cert_id: Some(cert.parent_id),
            standing_state: StandingState::Active,
            issued_at: now - Duration::minutes(10),
            expires_at: now + Duration::hours(3),
            operational_epoch_day: 20_999,
            operational_epoch_rev: 0,
            sealed_epoch_psk_b64: None,
            witness_sigs: vec![],
        };
        lease
            .sign_witnesses(&[&signers[1], &signers[2], &signers[3]])
            .unwrap();
        let payload = json!({
            "lease_id": lease.lease_id,
            "member_cert_id": cert.cert_id,
            "subnet": {"V4": [8, 8, 8]}
        });
        let attestations: Vec<_> = signers[1..4]
            .iter()
            .map(|(key, _)| {
                SigEnvelope::sign(key, membership::DOMAIN_SUBNET, &swarm, payload.clone()).unwrap()
            })
            .collect();
        let application = json!({
            "swarm_id": swarm,
            "membership": {
                "genesis": genesis,
                "certificate": cert,
                "subnet_attestations": attestations
            },
            "lease": lease.encode().unwrap()
        });
        Self {
            now,
            root,
            swarm,
            genesis,
            signers,
            member: lab.key,
            application,
            lease,
        }
    }

    fn sign(&self, cp: GovernanceEpochCheckpoint) -> Checkpoint {
        SigEnvelope::sign(&self.root, DOMAIN_GOV_CHECKPOINT, &self.swarm, cp).unwrap()
    }

    fn checkpoint(&self, generation: u64, count: usize) -> Checkpoint {
        let issued_at = self.now - Duration::hours(4 - generation as i64);
        self.sign(GovernanceEpochCheckpoint {
            generation,
            epoch_month: issued_at.format("%Y-%m").to_string(),
            issued_at,
            active_root_pubkey_b64: self.root.public_key_b64(),
            active_supernode_cert_ids: self.signers[..count]
                .iter()
                .map(|(_, sn)| sn.cert_id)
                .collect(),
            min_alg: AlgId::Ed25519V1,
            min_protocol_version: "1.0.0".into(),
            previous_min_protocol_version: None,
            announced_utc: None,
            sunset_utc: None,
            urgent_cve: false,
            urgent_cve_cosigs: vec![],
            trusted_zk_relay_domains: vec![],
        })
    }

    fn verify(&self, chain: &[Checkpoint]) -> Result<VerifiedRoster> {
        VerifiedRoster::verify(
            &self.genesis,
            &self.swarm,
            chain.len() as u64,
            chain,
            self.now,
        )
    }
}

#[test]
fn signed_removals_chain_each_prefix_and_authenticate_current_issuance() {
    let lab = Fixture::new();
    let mut chain = [lab.checkpoint(1, 5), lab.checkpoint(2, 4)];
    let head = lab.verify(&chain).unwrap();
    assert_eq!(head.effective_at(), chain[1].payload.issued_at);
    assert_eq!(head.roster().len(), 4);
    assert_eq!(
        head.history(),
        vec![
            lab.verify(&[]).unwrap().digest(),
            lab.verify(&chain[..1]).unwrap().digest(),
            head.digest()
        ]
    );
    let roundtrip: Vec<Checkpoint> =
        serde_json::from_slice(&serde_json::to_vec(&chain).unwrap()).unwrap();
    assert_eq!(lab.verify(&roundtrip).unwrap().digest(), head.digest());
    chain[0]
        .payload
        .trusted_zk_relay_domains
        .push("relay.example".into());
    assert!(lab.verify(&chain).is_err());
    chain[0] = lab.sign(chain[0].payload.clone());
    assert_ne!(lab.verify(&chain).unwrap().digest(), head.digest());

    let issue =
        |issuer: usize, membership: &Value, lease: &SwarmStandingLease, path: &[Checkpoint]| {
            SwarmDb::verify_issue_enrollment_with_chain(
                &lab.swarm,
                &lab.root.public_key_b64(),
                &lab.signers[issuer].0.public_key_b64(),
                membership,
                lease,
                lab.now,
                2,
                path,
            )
        };
    let membership = &lab.application["membership"];
    assert_eq!(
        issue(0, membership, &lab.lease, &chain).unwrap().cert_id,
        lab.lease.member_cert_id
    );
    assert!(issue(4, membership, &lab.lease, &chain).is_err());
    assert!(issue(0, membership, &lab.lease, &chain[..1]).is_err());
    let mut stale_cert = membership.clone();
    stale_cert["certificate"]["witness_sigs"]
        .as_array_mut()
        .unwrap()
        .truncate(1);
    assert!(issue(0, &stale_cert, &lab.lease, &chain).is_err());
    let mut removed = lab.lease.clone();
    removed.witness_sigs.clear();
    removed
        .sign_witnesses(&[&lab.signers[1], &lab.signers[4], &lab.signers[5]])
        .unwrap();
    assert!(issue(0, membership, &removed, &chain).is_err());
    let mut stale = chain[1].payload.clone();
    stale.issued_at = lab.lease.issued_at + Duration::seconds(1);
    chain[1] = lab.sign(stale);
    assert!(lab.verify(&chain).is_ok());
    assert!(issue(0, membership, &lab.lease, &chain).is_err());
}

#[test]
fn reject_invalid_signed_transitions_and_expired_rosters() {
    let lab = Fixture::new();
    let first = lab.checkpoint(1, 5);
    let next = lab.checkpoint(2, 4);
    let rejects = |change: fn(&mut GovernanceEpochCheckpoint)| {
        let mut cp = next.payload.clone();
        change(&mut cp);
        assert!(lab.verify(&[first.clone(), lab.sign(cp)]).is_err());
    };
    rejects(|cp| cp.generation = 3);
    rejects(|cp| cp.issued_at -= Duration::hours(1));
    rejects(|cp| cp.issued_at += Duration::hours(3));
    rejects(|cp| cp.active_root_pubkey_b64 = SwarmSigningKey::generate().unwrap().public_key_b64());
    rejects(|cp| cp.active_supernode_cert_ids[0] = Uuid::new_v4());
    rejects(|cp| {
        cp.active_supernode_cert_ids
            .push(cp.active_supernode_cert_ids[0])
    });
    rejects(|cp| cp.active_supernode_cert_ids.truncate(3));
    rejects(|cp| cp.min_protocol_version = "0.9.9".to_string());
    rejects(|cp| cp.min_protocol_version = "2.0.0".to_string());
    rejects(|cp| cp.sunset_utc = Some(DateTime::<Utc>::MAX_UTC));
    assert!(lab.verify(&[first.clone(), lab.checkpoint(2, 6)]).is_err());
    assert!(lab.verify(&vec![first; MAX_CHECKPOINTS + 1]).is_err());
    let expired = lab.genesis.payload.not_before_utc + Duration::days(SUPERNODE_TTL_DAYS);
    assert!(VerifiedRoster::verify(&lab.genesis, &lab.swarm, 0, &[], expired).is_err());
    assert!(VerifiedRoster::verify(&lab.genesis, &"cd".repeat(32), 0, &[], lab.now).is_err());
}

#[test]
fn sunset_stops_new_authority_at_deadline() {
    let lab = Fixture::new();
    let mut cp = lab.checkpoint(1, 5).payload;
    cp.min_protocol_version = "2.0.0".into();
    cp.announced_utc = Some(cp.issued_at);
    let sunset = cp.issued_at + Duration::days(30);
    cp.sunset_utc = Some(sunset);
    let chain = [lab.sign(cp)];
    assert!(lab.verify(&chain).is_ok());
    assert!(VerifiedRoster::verify_for_sync(&lab.genesis, &lab.swarm, 1, &chain, sunset).is_ok());
    assert!(VerifiedRoster::verify(&lab.genesis, &lab.swarm, 1, &chain, sunset).is_err());
}

#[tokio::test]
async fn local_installer_cannot_substitute_or_restore_retired_certificates() {
    let lab = Fixture::new();
    let temp = tempfile::tempdir().unwrap();
    let db = SwarmDb::open(&temp.path().join("swarm.db")).unwrap();
    pin_old(&db, &lab.application, &lab.member).await;
    let first = lab.checkpoint(1, 5);
    let roster: Vec<_> = lab.signers.iter().map(|(_, cert)| cert.clone()).collect();
    let mut swapped = roster[..5].to_vec();
    swapped[0].ed25519_pubkey_b64 = SwarmSigningKey::generate().unwrap().public_key_b64();
    assert!(db
        .install_governance_checkpoint(&first, &swapped, lab.now)
        .await
        .is_err());
    db.install_governance_checkpoint(&first, &roster[..5], lab.now)
        .await
        .unwrap();
    let replay = lab.checkpoint(2, 6);
    assert!(db
        .install_governance_checkpoint(&replay, &roster, lab.now)
        .await
        .is_err());
    db.install_governance_checkpoint(&lab.checkpoint(2, 4), &roster[..4], lab.now)
        .await
        .unwrap();
    assert_eq!(
        db.sync_profile_governance(&lab.swarm, None, lab.now)
            .await
            .unwrap(),
        Some(2)
    );
}

#[tokio::test]
async fn synchronization_pins_only_valid_history_and_honors_sunset_across_restart() {
    let lab = Fixture::new();
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("swarm.db");
    let db = SwarmDb::open(&path).unwrap();
    pin_old(&db, &lab.application, &lab.member).await;
    let first = lab.checkpoint(1, 5);
    // The second checkpoint reintroduces a retired ID. The first must
    // remain uninstalled if the complete response fails validation.
    let malformed = [first.clone(), lab.checkpoint(2, 6)];
    assert!(db
        .sync_renewal_history(&lab.swarm, &malformed, lab.now)
        .await
        .is_err());
    assert_eq!(
        db.sync_profile_governance(&lab.swarm, None, lab.now)
            .await
            .unwrap(),
        Some(0)
    );
    let mut valid = vec![first, lab.checkpoint(2, 4)];
    assert!(db
        .sync_renewal_history(&lab.swarm, &valid, lab.now)
        .await
        .unwrap());
    drop(db);

    let db = SwarmDb::open(&path).unwrap();
    assert!(!db
        .sync_renewal_history(&lab.swarm, &valid, lab.now)
        .await
        .unwrap());
    assert!(db
        .sync_renewal_history(&lab.swarm, &valid[..1], lab.now)
        .await
        .is_err());
    let sibling = [lab.checkpoint(1, 6), valid[1].clone()];
    assert!(lab.verify(&sibling).is_ok());
    assert!(db
        .sync_renewal_history(&lab.swarm, &sibling, lab.now)
        .await
        .is_err());
    let expected = lab.verify(&valid).unwrap();
    let pinned = db
        .renewal_head(&lab.swarm, 2, expected.roster(), lab.now)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pinned.digest(), expected.digest());

    let mut cutoff = lab.checkpoint(3, 4).payload;
    cutoff.min_protocol_version = "2.0.0".into();
    cutoff.announced_utc = Some(cutoff.issued_at);
    let sunset = cutoff.issued_at + Duration::days(30);
    cutoff.sunset_utc = Some(sunset);
    valid.push(lab.sign(cutoff));
    assert!(db
        .sync_renewal_history(&lab.swarm, &valid, sunset)
        .await
        .is_err());
    drop(db);

    // The signed boundary survives removal of the delivery and restart.
    let db = SwarmDb::open(&path).unwrap();
    assert!(db
        .sync_profile_governance(&lab.swarm, None, sunset)
        .await
        .is_err());
    assert!(db
        .sync_renewal_history(&lab.swarm, &valid[..2], sunset)
        .await
        .is_err());
}
