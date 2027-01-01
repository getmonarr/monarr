//! Synthetic transfer before the independent witness rehearsal. The issuer,
//! settler and witnesses keep their own keys. Only this process holds the
//! genesis signer and it never writes that key to the exchange.
use super::*;
use crate::{
    allocation::write_document, journal::Journal, local, mail_lab::synthetic_member, pair,
    service_probe,
};
use monarr_storage::payload::guard_legacy_path;
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, env, fs, os::unix::fs::DirBuilderExt};
use tokio::time::{sleep, timeout};

// Role, scope, other TLS endpoint, index in the A/B/C participant array.
const EDGES: [(&str, &str, usize, usize); 4] = [
    ("sender", "export", 1, 0),
    ("receiver", "receive", 0, 1),
    ("relay", "export", 3, 1),
    ("recipient", "receive", 2, 2),
];

fn create(path: &Path) {
    guard_legacy_path(path).unwrap();
    fs::DirBuilder::new().mode(0o700).create(path).unwrap();
}

fn save(dir: &Path, name: &str, data: &[u8]) {
    write_document(dir, name, data, false).unwrap();
}

struct Endpoint {
    pin: String,
    export_key: String,
}

impl Endpoint {
    fn new(root: &Path, role: &str) -> Self {
        let path = root.join(format!("{role}-transport"));
        pair::initialize(&path).unwrap();
        let cert = private_read(&path, "cert.der", 16384).unwrap();
        let key =
            SwarmSigningKey::from_pkcs8_der(private_read(&path, "exports.pk8", 1024).unwrap())
                .unwrap();
        Self {
            pin: hex::encode(Sha256::digest(cert.as_slice())),
            export_key: key.public_key_b64(),
        }
    }

    fn binding(&self, remote: &Self) -> String {
        json!([self.pin, remote.pin, self.export_key, false]).to_string()
    }
}

struct Participant {
    path: PathBuf,
    profile: String,
    trust: Trust,
    enrollment: Value,
    node: SwarmSigningKey,
    lease: SwarmStandingLease,
}

impl Participant {
    fn new(
        path: PathBuf,
        index: usize,
        network: &TestAuthority,
        server_key: &str,
        issuer_key: &str,
    ) -> Self {
        create(&path);
        let profile = Journal::open(&path).unwrap().profile();
        let (mailbox, bearer) = synthetic_member(index);
        let (enrollment, node, lease) = membership(network, mailbox);
        let trust = Trust {
            local_gateway: None,
            server: "https://mail.example.test".into(),
            server_key: server_key.into(),
            mailbox: mailbox.into(),
            swarm_id: lease.swarm_id_hex.clone(),
            issuer_key: issuer_key.into(),
        };
        save(&path, "member.pk8", node.pkcs8_der());
        save(&path, "standing.scap", lease.encode().unwrap().as_bytes());
        save(
            &path,
            "capmail-trust.json",
            &serde_json::to_vec(&trust).unwrap(),
        );
        save(&path, "capmail.token", bearer.as_bytes());
        Self {
            path,
            profile,
            trust,
            enrollment,
            node,
            lease,
        }
    }
}

pub struct Received {
    authority: TestAuthority,
    applicants: [Applicant; 2],
    participants: [Participant; 3],
    endpoints: [Endpoint; 4],
    incoming: PathBuf,
}

pub async fn prepare_received(dir: &Path, settler_key: &str) -> Option<Box<Received>> {
    if env::var("MYCELIUM_SERVICE_RECEIVED").as_deref() != Ok("1") {
        return None;
    }
    assert_eq!(env::var("MYCELIUM_SYNTHETIC_LAB").as_deref(), Ok("1"));
    assert_eq!(env::current_dir().unwrap(), dir);
    assert!(dir.ends_with("recipient/award-lab"));
    let incoming = dir.parent().unwrap().parent().unwrap().join("incoming");
    let input = incoming.join("pool/Synthetic.S01");
    assert_eq!(input.canonicalize().unwrap(), input);
    local::check_dir(&incoming, local::uid().unwrap(), false).unwrap();
    assert!(!dir.join("received.json").try_exists().unwrap());
    decode_ed25519_pubkey_b64(settler_key).unwrap();
    let issuer = env::var("LAB_REVIEW_PUBLIC").unwrap();
    decode_ed25519_pubkey_b64(&issuer).unwrap();
    assert_ne!(issuer, settler_key);
    let applicants = external::applicants().unwrap();
    let mut authority = service_roster(Some(settler_key), Some(&applicants));
    authority.now = Utc::now() - chrono::Duration::seconds(3);
    let server = SwarmSigningKey::generate().unwrap().public_key_b64();
    let participants = [
        Participant::new(incoming.join("sender"), 1, &authority, &server, &issuer),
        Participant::new(dir.join("profile"), 0, &authority, &server, &issuer),
        Participant::new(incoming.join("recipient"), 2, &authority, &server, &issuer),
    ];
    create(&participants[1].path.join("seeds"));
    let endpoints = EDGES.map(|(role, _, _, _)| Endpoint::new(&incoming, role));
    for (i, (role, scope, peer, member)) in EDGES.into_iter().enumerate() {
        let p = &participants[member];
        let policy = json!({
            "swarm_id": p.trust.swarm_id, "issuer_key": issuer,
            "root_key": authority.root.public_key_b64(), "governance_generation": 0,
            "server": p.trust.server, "server_key": server,
            "member_key": p.node.public_key_b64(), "profile_id": p.profile,
            "local_sha256": endpoints[i].pin, "peer_sha256": endpoints[peer].pin,
            "scopes": [scope, "reward"]
        });
        let request = json!({"mailbox": p.trust.mailbox, "membership": p.enrollment});
        let operator = incoming.join(format!("{role}-authority"));
        let bundle = incoming.join(format!("{role}-application"));
        create(&operator);
        create(&bundle);
        save(&operator, "policy.json", policy.to_string().as_bytes());
        save(&bundle, "request.json", request.to_string().as_bytes());
        save(
            &bundle,
            "standing.scap",
            p.lease.encode().unwrap().as_bytes(),
        );
    }
    let a = &participants[0];
    service_probe::publish_received(
        &input,
        &a.trust.swarm_id,
        &a.lease.member_cert_id.to_string(),
        &a.node,
    );
    // Neither the wallet nor its database is open while the ordinary services
    // own the profiles. The driver publishes the receipt manifest atomically.
    save(dir, "incoming.ready", b"1");
    timeout(Duration::from_secs(600), async {
        while !dir.join("received.json").try_exists().unwrap() {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("A to B to C delivery timed out");
    assert!(service_probe::service_value("PROFILE").unwrap() == participants[1].profile);
    Some(Box::new(Received {
        authority,
        applicants,
        participants,
        endpoints,
        incoming,
    }))
}

impl Received {
    // Reopen signed journals independently of the driver's transfer report.
    // Each directional grant must still name its original account and route.
    fn receipts(&self, edge: usize, db: &SwarmDb) -> (String, BTreeSet<(String, String, u64)>) {
        let (_, role, remote, index) = EDGES[edge];
        let p = &self.participants[index];
        let local = &self.endpoints[edge];
        let peer = &self.endpoints[remote];
        let binding = local.binding(peer);
        let provision = Provision::read(&p.path).unwrap();
        let cfg = &provision.cfg;
        p.trust.check(cfg).unwrap();
        assert!(provision.active.is_none() && cfg.membership == p.enrollment);
        assert!(provision.key.pkcs8_der() == p.node.pkcs8_der());
        assert!(provision.lease.expose_secret() == p.lease.encode().unwrap());
        // candidate() validates an offline grant without opening a session
        // or reading the database. Use the same verifier as ordinary login.
        let mut verifier = state(&p.path, db.clone());
        Arc::get_mut(&mut verifier)
            .unwrap()
            .signer
            .clone_from(&p.profile);
        let mut session = verifier
            .candidate(cfg, &provision.lease, &provision.key)
            .unwrap();
        assert!(session.scopes == [role, "reward"]);
        Auth::approved_permit(&session, role, &local.pin, &peer.pin).unwrap();
        let journal = Journal::open(&p.path).unwrap();
        assert!(journal.profile() == p.profile);
        assert!(journal.check_pin("tls", &binding).unwrap());
        if index == 1 {
            assert!(provision.trust == p.trust);
            assert!(
                credential(&p.path, "capmail.token", 513)
                    .unwrap()
                    .expose_secret()
                    == synthetic_member(0).1
            );
            let relay = &self.endpoints[2];
            let recipient = &self.endpoints[3];
            verifier.apply_handoff(&provision, &mut session);
            Auth::approved_permit(&session, "export", &relay.pin, &recipient.pin).unwrap();
            assert!(journal
                .check_pin(
                    &format!("handoff/{}", recipient.pin),
                    &relay.binding(recipient)
                )
                .unwrap());
        }
        let subject = session.member.transport_subject();
        let entries = journal.list("", 4, None).unwrap();
        assert_eq!(entries.len(), 3);
        let pool = entries[0].pool.clone();
        let mut files = BTreeSet::new();
        for entry in entries {
            let receipt = entry.active().unwrap();
            assert!(entry.pool == pool && entry.offset == entry.size);
            if role == "receive" {
                let (context, signer) = entry.paired_receipt().unwrap();
                assert!(entry.source.starts_with("peer:") && signer == peer.export_key);
                assert!(context.tls == binding && context.recipient == subject);
            } else {
                assert!(entry.source == format!("bind:{}", receipt.object_id));
            }
            assert!(files.insert((
                receipt.sha256.clone(),
                receipt.pieces_root.clone(),
                receipt.size
            )));
        }
        (pool, files)
    }

    pub(super) fn verify(
        self: Box<Self>,
        profile: &Path,
        profile_id: &str,
        db: &SwarmDb,
    ) -> ServiceIdentity {
        let b = &self.participants[1];
        assert!(b.path == profile && b.profile == profile_id);
        let owner = private_file(&profile.join("mycelium.lock"), false).unwrap();
        owner
            .try_lock()
            .expect("handoff daemon still owns wallet profile");
        let (a_pool, a) = self.receipts(0, db);
        let (b_pool, b) = self.receipts(1, db);
        let (c_pool, c) = self.receipts(3, db);
        assert!(a == b && b == c);
        assert!(a_pool != b_pool && a_pool != c_pool && b_pool != c_pool);
        assert!(b_pool == service_probe::service_value("POOL").unwrap());
        // Retire only the two verified approvals. Preserve the journal, lease,
        // member key, trust and bearer in place for reward-only re-enrollment.
        for (role, name) in [("receiver", "capmail.json"), ("relay", "handoff.json")] {
            let target = self
                .incoming
                .join(format!("{role}-application/retired.json"));
            assert!(!target.try_exists().unwrap());
            fs::rename(profile.join(name), target).unwrap();
        }
        let [_, b, _] = self.participants;
        ServiceIdentity {
            authority: self.authority,
            applicants: Some(self.applicants),
            enrollment: b.enrollment,
            node: b.node,
            lease: b.lease,
            server_key: b.trust.server_key,
        }
    }
}
