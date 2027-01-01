//! Test-only role separation for the synthetic three-episode exercise.
//! A fresh issuer owns one test key. The lab recipient can request only the
//! scripted enrollment, policy, probe and assignments. There is deliberately
//! no review or allocation operation here. Those run in the real offline CLI.
use super::{external::channel, Grant, Member, Policy, PolicyTerms, SIZE};
use crate::{allocation::write_document, issuer::read, local};
use monarr_swarm::{
    peer_transport::DOMAIN_RESCUE_PROBE,
    rewards::{
        allocation::funding::{Acceptance, Commitment, Offer, Quote},
        assignment::{Assignment, Job},
    },
};
use monarr_swarm_crypto::{SigEnvelope, SwarmSigningKey};
use serde::{de::DeserializeOwned, Serialize};
use std::path::Path;
use std::time::Duration;

pub enum ServiceIssuer {
    Embedded(SwarmSigningKey),
    Separate(String),
}

fn publish(dir: &Path, name: &str, data: &[u8]) {
    write_document(dir, name, data, false).unwrap();
    write_document(dir, &format!("{name}.ready"), b"1", false).unwrap();
}

async fn wait(dir: &Path, name: &str) {
    // Only the initial synthetic enrollment rendezvous includes two
    // complete paired transfers. All measurement deadlines stay unchanged.
    let seconds = if name == "enroll.request"
        && std::env::var("MYCELIUM_SERVICE_RECEIVED").as_deref() == Ok("1")
    {
        630
    } else {
        120
    };
    tokio::time::timeout(Duration::from_secs(seconds), async {
        while !dir.join(format!("{name}.ready")).try_exists().unwrap() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("synthetic issuer rendezvous");
}

async fn request<T: DeserializeOwned>(label: &str, data: &impl Serialize) -> T {
    let dir = channel().unwrap();
    publish(
        &dir,
        &format!("{label}.request"),
        &serde_json::to_vec(data).unwrap(),
    );
    wait(&dir, &format!("{label}.reply")).await;
    serde_json::from_slice(&read(&dir, &format!("{label}.reply"), 131072).unwrap()).unwrap()
}

// Keep the member and lease out of failed assertion diagnostics.
fn assert_same_terms<T: Serialize>(left: &T, right: &T) {
    assert!(serde_json::to_vec(left).unwrap() == serde_json::to_vec(right).unwrap());
}

// Keep one daemon and one authentication context across the actual private
// offer, acceptance and receipt commands. There is no transport connection.
pub(super) async fn with_member_cli(
    swarm: &std::sync::Arc<monarr_swarm::SwarmModule>,
    auth: &crate::auth::Auth,
    funding: impl std::future::Future<Output = ()>,
) {
    use crate::{control::Daemon, journal::Journal, rewards::Rewards};
    use std::{fs, os::unix::fs::PermissionsExt, sync::Arc};

    assert_eq!(std::env::var("MYCELIUM_SYNTHETIC_LAB").as_deref(), Ok("1"));
    let profile = swarm.paths().root();
    let dir = std::env::temp_dir().join("award-lab");
    assert_eq!(profile, dir.join("profile"));
    let uid = local::uid().unwrap();
    local::check_dir(&dir, uid, false).unwrap();
    let daemon = Arc::new(
        Daemon::new(
            Arc::clone(swarm),
            Journal::open(profile).unwrap(),
            None,
            None,
            None,
            auth.clone(),
            Rewards::open(profile).unwrap(),
        )
        .unwrap(),
    );
    let socket = dir.join("consent.sock");
    monarr_storage::payload::guard_legacy_path(&socket).unwrap();
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600)).unwrap();
    let mut funding = Box::pin(funding);
    let mut served = 0;
    loop {
        tokio::select! {
            () = &mut funding => break,
            next = listener.accept() => {
                let (stream, _) = next.unwrap();
                assert_eq!(stream.peer_cred().unwrap().uid(), uid);
                Box::pin(local::serve_client(Arc::clone(&daemon), stream)).await.unwrap();
                served += 1;
            }
        }
    }
    drop(listener);
    fs::remove_file(socket).unwrap();
    assert!(served >= 3);
}

impl ServiceIssuer {
    pub fn public_key_b64(&self) -> String {
        match self {
            Self::Embedded(sk) => sk.public_key_b64(),
            Self::Separate(key) => key.clone(),
        }
    }

    pub async fn enroll(&self, operator: &Path, bundle: &Path) -> Vec<u8> {
        match self {
            Self::Embedded(sk) => {
                write_document(operator, "issuer.pk8", sk.pkcs8_der(), false).unwrap();
                let result = crate::issuer::issue(operator, bundle, true).unwrap();
                assert_eq!(result["signed"], true);
                assert_eq!(result["peer_pinned"], false);
                read(bundle, "capmail.json", 131072).unwrap().to_vec()
            }
            Self::Separate(_) => {
                let dir = channel().unwrap();
                let application = dir.join("application");
                local::check_dir(&application, local::uid().unwrap(), true).unwrap();
                for name in ["request.json", "standing.scap"] {
                    write_document(
                        &application,
                        name,
                        &read(bundle, name, 131072).unwrap(),
                        false,
                    )
                    .unwrap();
                }
                publish(
                    &dir,
                    "enroll.request",
                    &read(operator, "policy.json", 16384).unwrap(),
                );
                wait(&dir, "enroll.reply").await;
                read(&application, "capmail.json", 131072).unwrap().to_vec()
            }
        }
    }

    pub async fn renew(&self, membership: &serde_json::Value, standing: &str) -> Vec<u8> {
        assert!(matches!(self, Self::Separate(_)));
        let dir = channel().unwrap();
        let application = dir.join("renewal-application");
        local::check_dir(&application, local::uid().unwrap(), true).unwrap();
        let request =
            serde_json::json!({"mailbox":"member0@mail.example.test","membership":membership});
        write_document(
            &application,
            "request.json",
            &serde_json::to_vec(&request).unwrap(),
            false,
        )
        .unwrap();
        write_document(&application, "standing.scap", standing.as_bytes(), false).unwrap();
        publish(&dir, "renew.request", b"1");
        wait(&dir, "renew.reply").await;
        read(&application, "capmail.json", 131072).unwrap().to_vec()
    }

    pub async fn policy(&self, terms: PolicyTerms) -> Policy {
        match self {
            Self::Embedded(sk) => Policy {
                signature: sk.sign_b64(&terms.signing_bytes().unwrap()),
                terms,
            },
            Self::Separate(_) => request("policy", &terms).await,
        }
    }

    pub async fn probe(&self, grant: Grant, negative: bool) -> SigEnvelope<Grant> {
        match self {
            Self::Embedded(sk) => {
                SigEnvelope::sign(sk, DOMAIN_RESCUE_PROBE, &grant.swarm_id.clone(), grant).unwrap()
            }
            Self::Separate(_) => {
                request(if negative { "misdirected" } else { "probe" }, &grant).await
            }
        }
    }

    pub async fn fund(
        &self,
        actor: &Member,
        grant: &Grant,
        member: &SwarmSigningKey,
        authority_key: &str,
    ) {
        assert!(matches!(self, Self::Separate(_)));
        let mut quote = Quote {
            target: actor.clone(),
            grant: grant.clone(),
            latest_qualification: grant.qualified_at,
            batch_plan_sha256: None,
            valid_until: grant.accepted_at + 90,
            rate_mbp_per_hour: grant.supplement_mbp_per_hour().unwrap(),
        };
        // Ask for the full service first. Only the later plan can supply
        // the budget cap and bind the second signature to this round.
        quote.grant.bonus_limit_mbp = None;
        let mut offer: Offer = request("offer", &quote).await;
        assert_same_terms(&offer.quote, &quote);
        if let Some(limit) = grant.bonus_limit_mbp {
            assert_eq!(limit, 1);
            let planned: Quote = request("planning", &offer).await;
            let digest = planned.batch_plan_sha256.as_deref().unwrap();
            assert!(
                digest.len() == 64
                    && digest
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            );
            quote.grant.bonus_limit_mbp = Some(limit);
            quote.batch_plan_sha256 = Some(digest.to_owned());
            assert_same_terms(&planned, &quote);
            offer = request("planned", &planned).await;
            assert_same_terms(&offer.quote, &quote);
        }
        let acceptance = if grant.bonus_limit_mbp.is_some() {
            // The private member command is the only signer in this run.
            // Require fresh consent on the exact scoped terms before forwarding.
            let signed: Acceptance = request("consent", &offer).await;
            assert_same_terms(&signed.offer, &offer);
            assert!(signed.scope_sha256.is_some());
            signed.verify().unwrap();
            signed
        } else {
            offer.accept(member).unwrap()
        };
        // Only the offline CLI holds the funding key. Use the original
        // authority pin, never a key learned from the exchange.
        let mut commitment: Commitment = request("funding", &acceptance).await;
        commitment.verify(authority_key, &acceptance).unwrap();
        assert_eq!(commitment.maximum_mbp, grant.bonus_limit_mbp.unwrap_or(8));
        let now = chrono::Utc::now().timestamp();
        assert!((grant.accepted_at..=now).contains(&commitment.committed_at));
        assert!(now < quote.valid_until.min(quote.grant.term_end));
        assert!(commitment
            .verify(&self.public_key_b64(), &acceptance)
            .is_err());
        commitment.committed_at += 1;
        assert!(commitment.verify(authority_key, &acceptance).is_err());
    }

    pub async fn job(&self, label: &str, assignment: Assignment) -> Job {
        assert!(matches!(self, Self::Separate(_)));
        request(label, &assignment).await
    }
}

// Require the production CLI for the two actual funded observations. The
// negative fixtures still need deliberately invalid jobs from the test signer.
fn funded_job(dir: &Path, assignment: Assignment) -> Vec<u8> {
    use std::process::{Command, Stdio};
    let daemon = std::path::PathBuf::from(std::env::var_os("LAB_JOB_COMMAND").unwrap());
    assert!(daemon.is_absolute());
    let draft = assignment.clone().into_draft();
    let id = &draft.id;
    write_document(
        dir,
        &format!("draft-{id}.json"),
        &serde_json::to_vec(&draft).unwrap(),
        false,
    )
    .unwrap();
    let run = |confirmation: Option<&str>, denied: bool| {
        let mut command = Command::new(&daemon);
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", dir)
            .env("TMPDIR", dir)
            .current_dir(dir)
            .stdin(Stdio::null())
            .args(["issue-rescue-job", "--reviewer"])
            .arg(dir)
            .args(["--id", id]);
        if let Some(digest) = confirmation {
            command.args(["--execute", "--confirm", digest]);
        }
        let reply = command.output().unwrap();
        if denied {
            assert!(!reply.status.success() && reply.stdout.is_empty());
            assert!(
                reply.stderr.starts_with(b"myceliumd: rescue job held") && reply.stderr.len() < 150
            );
            return serde_json::Value::Null;
        }
        assert!(reply.status.success() && reply.stderr.is_empty());
        let summary: serde_json::Value = serde_json::from_slice(&reply.stdout).unwrap();
        assert_eq!(summary["preview"], confirmation.is_none());
        assert_eq!(summary["signed"], confirmation.is_some());
        assert_eq!(summary["posted"], false);
        summary
    };
    let file = format!("job-{id}.json");
    let preview = run(None, false);
    let digest = preview["confirmation_sha256"].as_str().unwrap();
    run(Some(&"0".repeat(64)), true);
    assert!(!dir.join(&file).exists());
    assert_eq!(run(Some(digest), false)["replayed"], false);
    let raw = read(dir, &file, 16384).unwrap();
    assert_eq!(run(Some(digest), false)["replayed"], true);
    assert!(read(dir, &file, 16384).unwrap().as_slice() == raw.as_slice());
    let job = Job::from_bounded_json(&raw).unwrap();
    assert_same_terms(&job.payload, &assignment);
    raw.to_vec()
}

// Accept a fixed sequence of typed inputs under a newly generated lab key.
// The separate process retains the issued jobs for subsequent comparison.
pub async fn serve(state: &Path) {
    let dir = channel().unwrap();
    let reviewer = state.join("reviewer");
    local::check_dir(&reviewer, local::uid().unwrap(), true).unwrap();
    let issuer = SwarmSigningKey::generate().unwrap();
    write_document(&reviewer, "issuer.pk8", issuer.pkcs8_der(), false).unwrap();
    publish(state, "public", issuer.public_key_b64().as_bytes());
    wait(&dir, "enroll.request").await;
    let application = dir.join("application");
    write_document(
        &reviewer,
        "policy.json",
        &read(&dir, "enroll.request", 16384).unwrap(),
        false,
    )
    .unwrap();
    let issued = crate::issuer::issue(&reviewer, &application, true).unwrap();
    assert_eq!(issued["signed"], true);
    assert_eq!(issued["peer_pinned"], false);
    std::fs::rename(reviewer.join("policy.json"), state.join("enrollment.json")).unwrap();
    publish(&dir, "enroll.reply", b"1");
    let mut policy = None;
    let mut grant = None;
    let authority = std::env::var("LAB_SETTLER_PUBLIC").unwrap();
    let integrated = std::env::var("MYCELIUM_INTEGRATED_REWARD").as_deref() == Ok("1");
    let batch = super::batch_enabled(integrated);
    for label in [
        "policy",
        "probe",
        "offer",
        "planned",
        "misdirected",
        "job0",
        "alias0",
        "job1",
        "interrupt",
        "alias1",
    ] {
        if (label == "offer" && !integrated) || (label == "planned" && !batch) {
            continue;
        }
        let input = format!("{label}.request");
        wait(&dir, &input).await;
        let bytes = read(&dir, &input, 131072).unwrap();
        let reply = match label {
            "policy" => {
                let terms: PolicyTerms = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(terms.authority_key, authority);
                assert_eq!(terms.issuer_key, issuer.public_key_b64());
                let signed = Policy {
                    signature: issuer.sign_b64(&terms.signing_bytes().unwrap()),
                    terms,
                };
                policy = Some(signed.clone());
                serde_json::to_vec(&signed).unwrap()
            }
            "probe" | "misdirected" => {
                let g: Grant = serde_json::from_slice(&bytes).unwrap();
                let terms = &policy.as_ref().unwrap().terms;
                assert_eq!(g.policy_digest, terms.commitment().unwrap());
                assert_eq!(g.size_bytes, SIZE);
                assert_eq!(g.bonus_limit_mbp, batch.then_some(1));
                assert_eq!(g.pack.unwrap().first_piece, u32::from(label == "probe"));
                if label == "probe" {
                    grant = Some(g.clone());
                }
                let signed =
                    SigEnvelope::sign(&issuer, DOMAIN_RESCUE_PROBE, &terms.swarm_id, g).unwrap();
                serde_json::to_vec(&signed).unwrap()
            }
            "offer" | "planned" => {
                // Sign only the original enrolled member's approved episode,
                // never an alias, the misdirected probe or a different rate.
                let quote: Quote = serde_json::from_slice(&bytes).unwrap();
                let mut approved = grant.clone().unwrap();
                if label == "offer" {
                    approved.bonus_limit_mbp = None;
                    assert!(quote.batch_plan_sha256.is_none());
                } else {
                    let planned: Quote =
                        serde_json::from_slice(&read(&dir, "planning.reply", 131072).unwrap())
                            .unwrap();
                    assert!(quote.batch_plan_sha256.is_some());
                    assert_same_terms(&quote, &planned);
                }
                assert_same_terms(&quote.grant, &approved);
                let original: serde_json::Value =
                    serde_json::from_slice(&read(&application, "capmail.json", 131072).unwrap())
                        .unwrap();
                let access = &original["access"]["payload"];
                let target = &quote.target;
                assert!(
                    target.swarm_id == approved.swarm_id
                        && target.issuer_key == issuer.public_key_b64()
                        && target.member_id == approved.member_id
                        && target.member_key == approved.member_key
                        && target.member_id == access["member_id"]
                        && target.member_key == access["member_key"]
                        && target.lease_id == access["lease_id"]
                        && target.profile_id == access["profile_id"]
                );
                assert_eq!(quote.latest_qualification, approved.qualified_at);
                assert_eq!(quote.valid_until, approved.accepted_at + 90);
                assert_eq!(quote.rate_mbp_per_hour, 167);
                assert_eq!(approved.supplement_mbp_per_hour().unwrap(), 167);
                serde_json::to_vec(&quote.issue(&issuer).unwrap()).unwrap()
            }
            _ => {
                let a: Assignment = serde_json::from_slice(&bytes).unwrap();
                assert!(a.endpoint.ip().is_loopback() && a.manifest_sha256.is_some());
                assert_same_terms(&a.approval.payload, grant.as_ref().unwrap());
                if batch && matches!(label, "job0" | "job1") {
                    funded_job(&reviewer, a)
                } else {
                    let job = a.issue(&issuer, chrono::Utc::now().timestamp()).unwrap();
                    job.to_bounded_json().unwrap()
                }
            }
        };
        write_document(state, &format!("{label}.json"), &reply, false).unwrap();
        publish(&dir, &format!("{label}.reply"), &reply);
    }

    // The automatic exercise hands this test key to a separate HTTPS
    // profile issuer after this process exits. No manual replacement.
    if std::env::var("LAB_SCHEDULED_REWARD").as_deref() == Ok("1") {
        return;
    }
    // Keep the original application intact for the reviewer's reconstruction
    // of the service period. Authorize only a new lease on the same enrollment.
    wait(&dir, "renew.request").await;
    let renewal = dir.join("renewal-application");
    let request = |path: &Path| {
        serde_json::from_slice::<serde_json::Value>(&read(path, "request.json", 131072).unwrap())
            .unwrap()
    };
    let first = request(&application);
    let next = request(&renewal);
    assert!(first["mailbox"] == next["mailbox"]);
    for field in ["genesis", "certificate"] {
        assert!(first["membership"][field] == next["membership"][field]);
    }
    std::fs::rename(state.join("enrollment.json"), reviewer.join("policy.json")).unwrap();
    let issued = crate::issuer::issue(&reviewer, &renewal, true).unwrap();
    assert_eq!(issued["signed"], true);
    assert_eq!(issued["scopes"], serde_json::json!(["reward"]));
    assert_eq!(issued["peer_pinned"], false);
    std::fs::rename(reviewer.join("policy.json"), state.join("enrollment.json")).unwrap();
    publish(&dir, "renew.reply", b"1");
}
