//! Test-only provisioning. The real witness programs generate and retain
//! all four private keys. Only public enrolment and signed evidence return.
use super::*;
use crate::{allocation::write_document, issuer::read, witness::Trust};
use monarr_swarm::{
    renewal::governance::VerifiedRoster,
    rewards::{
        assignment::{verify_reply, Assignment, Job},
        Check,
    },
};
use monarr_swarm_crypto::{certs::SwarmStandingLease, decode_ed25519_pubkey_b64, SwarmSigningKey};
use serde::Deserialize;
use serde_json::Value;
use std::{net::SocketAddr, path::PathBuf};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Applicant {
    pub observer_key: String,
    pub witness_key: String,
}

pub struct Enrollment {
    pub membership: Value,
    pub lease: SwarmStandingLease,
    pub applicant: Applicant,
}

pub struct Witness {
    pub auxiliary: SwarmSigningKey,
    pub external: Option<Enrollment>,
}

impl Witness {
    pub fn public_key(&self) -> String {
        self.external.as_ref().map_or_else(
            || self.auxiliary.public_key_b64(),
            |w| w.applicant.witness_key.clone(),
        )
    }
}

pub(crate) fn channel() -> Option<PathBuf> {
    assert_eq!(std::env::var("MYCELIUM_SYNTHETIC_LAB").as_deref(), Ok("1"));
    let dir = PathBuf::from(std::env::var_os("MYCELIUM_WITNESS_EXCHANGE")?);
    assert_eq!(dir.canonicalize().unwrap(), dir);
    monarr_storage::payload::guard_legacy_path(&dir).unwrap();
    crate::local::check_dir(&dir, crate::local::uid().unwrap(), false).unwrap();
    Some(dir)
}

pub fn applicants() -> Option<[Applicant; 2]> {
    let dir = channel()?;
    let mut keys = std::collections::BTreeSet::new();
    Some([0, 1].map(|i| {
        let worker: Applicant =
            serde_json::from_slice(&read(&dir, &format!("public-{i}.json"), 1024).unwrap())
                .unwrap();
        for key in [&worker.observer_key, &worker.witness_key] {
            assert!(keys.insert(decode_ed25519_pubkey_b64(key).unwrap()));
        }
        worker
    }))
}

impl Enrollment {
    #[allow(clippy::too_many_arguments)]
    pub async fn collect(
        &self,
        i: usize,
        seeder: &SwarmTransportIdentity,
        issuer: &ServiceIssuer,
        meta: &[u8],
        probe: RescueProbe<'_>,
        host: Host<'_>,
    ) -> Check {
        let dir = channel().unwrap();
        let observer_id = self.lease.member_cert_id.to_string();
        let observer_key = self.applicant.observer_key.clone();
        // One opaque connection per witness. Leave the listener open through
        // all negative checks and replay so an extra dial cannot go unnoticed.
        let id = (i + 1).to_string().repeat(32);
        let root = dir.join("responses");
        crate::local::check_dir(&root, crate::local::uid().unwrap(), true).unwrap();
        let marker = root.join(format!("bound-{id}.json"));
        let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = relay.local_addr().unwrap();
        let relay_task = tokio::spawn(async move {
            let (mut client, remote) = relay.accept().await.unwrap();
            assert!(remote.ip().is_loopback());
            let address: Value = serde_json::from_slice(&fs::read(marker).unwrap()).unwrap();
            let source: SocketAddr = serde_json::from_value(address["listen"].clone()).unwrap();
            assert!(source.ip().is_loopback());
            let mut peer = TcpStream::connect(source).await.unwrap();
            client.set_nodelay(true).unwrap();
            peer.set_nodelay(true).unwrap();
            let counts = tokio::io::copy_bidirectional(&mut client, &mut peer)
                .await
                .unwrap();
            assert!(counts.0 > 0 && counts.1 > 0);
            relay
        });
        let now = Utc::now();
        let target = probe.member;
        let genesis = serde_json::from_value(self.membership["genesis"].clone()).unwrap();
        let roster = VerifiedRoster::verify(&genesis, &target.swarm_id, 0, &[], now).unwrap();
        let expires_at = probe.approval.payload.term_end;
        let assignment = Assignment {
            id: id.clone(),
            issued_at: now.timestamp(),
            expires_at,
            endpoint,
            observer_id,
            observer_lease_id: self.lease.lease_id.to_string(),
            observer_key,
            witness_key: self.applicant.witness_key.clone(),
            target: target.clone(),
            governance_digest: roster.digest(),
            revocation_delta_seq: seeder.revocation_delta_seq,
            metainfo_sha256: hex::encode(Sha256::digest(meta)),
            manifest_sha256: Some(hex::encode(Sha256::digest(host.manifest))),
            deadline_ms: probe.deadline_ms,
            policy: probe.policy.clone(),
            approval: probe.approval.clone(),
        };
        let job = issuer.job(&format!("job{i}"), assignment).await;
        let trust = Trust {
            swarm_id: target.swarm_id.clone(),
            root_key: genesis.payload.root_pubkey_b64.clone(),
            issuer_key: issuer.public_key_b64(),
            authority_key: probe.policy.terms.authority_key.clone(),
            endpoint,
            target_id: target.member_id.clone(),
            target_key: target.member_key.clone(),
            membership: self.membership.clone(),
            governance_generation: 0,
            governance_digest: roster.digest(),
            governance: vec![],
            revocation_delta_seq: seeder.revocation_delta_seq,
            revoked: vec![],
            epoch_day: self.lease.operational_epoch_day,
            epoch_revision: self.lease.operational_epoch_rev,
            epoch_sha256: hex::encode(Sha256::digest(seeder.epoch_psk)),
            checked_at: now.timestamp(),
            expires_at,
        };
        let bundle = dir.join(format!("job-{i}"));
        fs::DirBuilder::new().mode(0o700).create(&bundle).unwrap();
        let put = |name: &str, data: &[u8]| write_document(&bundle, name, data, false).unwrap();
        put("trust.json", &serde_json::to_vec(&trust).unwrap());
        put("standing.scap", self.lease.encode().unwrap().as_bytes());
        put("epoch.key", &seeder.epoch_psk);
        put("metainfo.torrent", meta);
        put(&format!("job-{id}.json"), &job.to_bounded_json().unwrap());
        let rpc = host
            .start(
                &dir,
                &root,
                i,
                &job,
                &trust,
                &seeder.epoch_psk,
                meta,
                issuer,
            )
            .await;
        write_document(&dir, &format!("ready-{i}"), b"1", false).unwrap();
        let output = format!("check-{i}.json");
        tokio::time::timeout(Duration::from_secs(60), async {
            host.refresh_bound(&dir, &root, i, &job).await;
            while !dir.join(&output).try_exists().unwrap() {
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        })
        .await
        .unwrap();
        let relay = tokio::time::timeout(Duration::from_secs(3), relay_task)
            .await
            .unwrap()
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), relay.accept())
                .await
                .is_err()
        );
        rpc.abort();
        assert!(rpc.await.unwrap_err().is_cancelled());
        let bytes = read(&dir, &output, 96 * 1024).unwrap();
        let receipt = read(&dir, &format!("receipt-{i}.json"), 16 * 1024).unwrap();
        let verify = |job| {
            verify_reply(
                job,
                &target.swarm_id,
                &target.issuer_key,
                &receipt,
                &bytes,
                Utc::now().timestamp(),
            )
        };
        let mut alias = job.payload.clone();
        alias.id = Uuid::new_v4().simple().to_string();
        let alias = issuer.job(&format!("alias{i}"), alias).await;
        assert!(verify(&alias).is_err());
        verify(&job).unwrap()
    }
}

pub struct Host<'a> {
    pub swarm: &'a Arc<SwarmModule>,
    pub auth: &'a crate::auth::Auth,
    pub mail: &'a crate::mail_lab::MailLab,
    pub manifest: &'a [u8],
    pub approved: &'a Path,
    pub socket: &'a Path,
}

impl Host<'_> {
    // The coordinator requests this only after the responder commits its
    // claim and binds. Neither witness process may dial before our reply.
    async fn refresh_bound(&self, dir: &Path, root: &Path, i: usize, job: &Job) {
        let request = format!("refresh-{i}.sha256");
        while !dir.join(&request).try_exists().unwrap() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let digest = hex::encode(Sha256::digest(job.to_bounded_json().unwrap()));
        let id = &job.payload.id;
        assert_eq!(
            read(dir, &request, 64).unwrap().as_slice(),
            digest.as_bytes()
        );
        let claim = read(root, &format!("answered-{id}.sha256"), 64).unwrap();
        assert_eq!(claim.as_slice(), digest.as_bytes());
        let marker = read(root, &format!("bound-{id}.json"), 2048).unwrap();
        let bound: Value = serde_json::from_slice(&marker).unwrap();
        assert_eq!(bound["job_sha256"], digest);
        let actor = self.auth.authorize("reward").unwrap();
        assert_eq!(actor.lease_id, job.payload.target.lease_id);
        let before = self.mail.report();
        self.auth.lab_refresh(self.mail).await.unwrap();
        let after = self.mail.report();
        assert!(self.auth.authorize("reward").unwrap() == actor);
        for selector in ["implicit", "explicit"] {
            assert_eq!(
                after[selector][0],
                before[selector][0].as_u64().unwrap() + 1
            );
        }
        write_document(
            dir,
            &format!("refreshed-{i}.sha256"),
            digest.as_bytes(),
            false,
        )
        .unwrap();
    }

    // Only the test host supplies synthetic mailbox trust. Use the same
    // responder and Unix control path as an operator running myceliumd.
    #[allow(clippy::too_many_arguments)]
    async fn start(
        &self,
        dir: &Path,
        root: &Path,
        i: usize,
        job: &Job,
        trust: &Trust,
        epoch: &[u8],
        meta: &[u8],
        issuer: &ServiceIssuer,
    ) -> tokio::task::JoinHandle<()> {
        use crate::{
            control::Daemon, journal::Journal, local, responder::Responder, rewards::Rewards,
        };
        let uid = local::uid().unwrap();
        self.provision(root, job, trust, epoch, meta);
        self.auth.lab_refresh(self.mail).await.unwrap();
        let profile = self.swarm.paths().root();
        let response = Responder::new(root, Some(self.socket), true).unwrap();
        let daemon = Arc::new(
            Daemon::new(
                self.swarm.clone(),
                Journal::open(profile).unwrap(),
                Some(self.socket.to_owned()),
                None,
                None,
                self.auth.clone(),
                Rewards::open(profile).unwrap(),
            )
            .unwrap()
            .with_responder(Some(response)),
        );
        if i == 1 {
            let mut extra = job.payload.clone();
            extra.id = Uuid::new_v4().simple().to_string();
            let interrupted = issuer.job("interrupt", extra).await;
            self.provision(root, &interrupted, trust, epoch, meta);
            self.interrupt(&daemon, root, &interrupted.payload.id).await;
        }
        let socket = dir.join(format!("seeder-{i}.socket"));
        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        tokio::spawn(async move {
            let mut clients = tokio::task::JoinSet::<std::io::Result<()>>::new();
            loop {
                tokio::select! {
                    Some(result)=clients.join_next(),if !clients.is_empty()=>{result.unwrap().unwrap();},
                    client=listener.accept()=>{
                        let (stream,_)=client.unwrap();
                        assert_eq!(stream.peer_cred().unwrap().uid(),uid);
                        clients.spawn(local::serve_client(daemon.clone(),stream));
                    }
                }
            }
        })
    }
    fn provision(&self, root: &Path, job: &Job, trust: &Trust, epoch: &[u8], meta: &[u8]) {
        let bundle = root.join(&job.payload.id);
        let uid = crate::local::uid().unwrap();
        crate::local::check_dir(&bundle, uid, true).unwrap();
        let put = |name: &str, data: &[u8]| write_document(&bundle, name, data, false).unwrap();
        let approvals = read(self.approved, "approvals.json", 1024 * 1024).unwrap();
        let bytes = job.to_bounded_json().unwrap();
        let consent = serde_json::json!({
            "job_sha256":hex::encode(Sha256::digest(&bytes)),
            "approvals_sha256":hex::encode(Sha256::digest(approvals.as_slice())),
            "authority_key":trust.authority_key,
            "listen":"127.0.0.1:0",
            "governance_generation":trust.governance_generation,
            "governance":trust.governance,
            "revocation_delta_seq":trust.revocation_delta_seq,"revoked":trust.revoked,
            "epoch_revision":trust.epoch_revision,"epoch_sha256":trust.epoch_sha256,
            "checked_at":trust.checked_at,"expires_at":trust.expires_at
        });
        put("job.json", &bytes);
        put("manifest.json", self.manifest);
        put("consent.json", consent.to_string().as_bytes());
        put("epoch.key", epoch);
        put("approvals.json", &approvals);
        put(
            &format!("{}.torrent", job.payload.approval.payload.info_hash_v1),
            meta,
        );
    }

    // Hold the peer before Noise. Withdrawing the mailbox must actively
    // close even this idle connection and keep that consumed ID terminal.
    async fn interrupt(&self, daemon: &Arc<crate::control::Daemon>, root: &Path, id: &str) {
        use crate::control::Request;
        use tokio::io::AsyncReadExt;
        let request = || Request::AnswerRescue {
            id: id.to_owned(),
            execute: true,
        };
        let marker = format!("bound-{id}.json");
        let pending = daemon.execute(request());
        let revoke = async {
            let endpoint = loop {
                if let Ok(bytes) = read(root, &marker, 2048) {
                    if let Ok(value) = serde_json::from_slice::<Value>(&bytes) {
                        break serde_json::from_value::<SocketAddr>(value["listen"].clone())
                            .unwrap();
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            };
            assert!(endpoint.ip().is_loopback());
            let mut peer = TcpStream::connect(endpoint).await.unwrap();
            self.mail.revoke(0, true);
            assert_eq!(
                self.auth.lab_refresh(self.mail).await.unwrap_err(),
                "capmail_access_denied"
            );
            assert_eq!(
                tokio::time::timeout(Duration::from_secs(3), peer.read(&mut [0u8; 1]))
                    .await
                    .unwrap()
                    .unwrap(),
                0
            );
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(25), async {
            tokio::join!(pending, revoke)
        })
        .await
        .unwrap();
        assert_eq!(result.unwrap_err(), "rescue_held");
        self.mail.revoke(0, false);
        self.auth.lab_refresh(self.mail).await.unwrap();
        assert_eq!(
            daemon.execute(request()).await.unwrap_err(),
            "rescue_consumed"
        );
    }
}
