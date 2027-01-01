//! Synthetic issuer and candidate. No member or ledger processes.
use super::{local, offer::run, write_document, Policy, SwarmSigningKey, Trust};
use monarr_swarm::rewards::{
    allocation::funding::{Offer, Quote},
    Grant, Member, PolicyTerms,
};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use uuid::Uuid;

struct Setup {
    _parent: tempfile::TempDir,
    dir: PathBuf,
    signer: SwarmSigningKey,
    member: SwarmSigningKey,
    authority: SwarmSigningKey,
    trust: Trust,
    quote: Quote,
}

impl Setup {
    fn new(batch_only: bool) -> Self {
        let parent = tempfile::tempdir().unwrap();
        let dir = parent.path().canonicalize().unwrap().join("issuer");
        local::check_dir(&dir, local::uid().unwrap(), true).unwrap();
        let signer = SwarmSigningKey::generate().unwrap();
        let authority = SwarmSigningKey::generate().unwrap();
        let member = SwarmSigningKey::generate().unwrap();
        let key = || SwarmSigningKey::generate().unwrap().public_key_b64();
        let now = chrono::Utc::now().timestamp();
        let trust = Trust {
            issuer_key: signer.public_key_b64(),
            authority_key: authority.public_key_b64(),
            swarm_id: "01".repeat(32),
            daily_mbp: 200_000,
            funded_mbp: Some(500_000),
            require_bound_review: true,
            require_assignments: true,
            batch_only,
        };
        let terms = PolicyTerms {
            swarm_id: trust.swarm_id.clone(),
            issuer_key: trust.issuer_key.clone(),
            authority_key: trust.authority_key.clone(),
            witness_keys: vec![key(), key()],
            valid_from: now - 60,
            expires_at: now + 7 * 86400,
            posting_allowed: true,
            require_coverage: false,
            member_daily_mbp: 20_000,
            subnet_daily_mbp: 100_000,
            swarm_daily_mbp: 200_000,
        };
        let policy = Policy {
            signature: signer.sign_b64(&terms.signing_bytes().unwrap()),
            terms,
        };
        let target = Member {
            swarm_id: trust.swarm_id.clone(),
            issuer_key: trust.issuer_key.clone(),
            member_key: member.public_key_b64(),
            profile_id: key(),
            member_id: Uuid::new_v4().to_string(),
            lease_id: Uuid::new_v4().to_string(),
        };
        let grant = Grant {
            member_id: target.member_id.clone(),
            member_key: target.member_key.clone(),
            swarm_id: trust.swarm_id.clone(),
            policy_digest: policy.terms.commitment().unwrap(),
            reservation_id: Uuid::new_v4().simple().to_string(),
            edition_id: "02".repeat(32),
            generation: "03".repeat(32),
            info_hash_v1: "04".repeat(20),
            pieces_root: "05".repeat(32),
            subnet_tag: "06".repeat(32),
            pack: None,
            bonus_limit_mbp: None,
            coverage_v1: None,
            size_bytes: 5 * 1024 * 1024,
            piece_bytes: 16384,
            audio_or_ebook: true,
            verified_at_acceptance: 4,
            accepted_at: now,
            qualified_at: now,
            term_end: now + 3600,
        };
        let quote = Quote {
            target,
            grant,
            latest_qualification: now,
            valid_until: now + 600,
            rate_mbp_per_hour: 38,
            batch_plan_sha256: None,
        };
        write_document(
            &dir,
            "rewards-policy.json",
            &serde_json::to_vec(&policy).unwrap(),
            false,
        )
        .unwrap();
        write_document(
            &dir,
            "reward-trust.json",
            &serde_json::to_vec(&trust).unwrap(),
            false,
        )
        .unwrap();
        let setup = Self {
            _parent: parent,
            dir,
            signer,
            member,
            authority,
            trust,
            quote,
        };
        setup.publish(if batch_only { "candidate" } else { "quote" }, &setup.quote);
        setup
    }
    fn name(&self, kind: &str) -> String {
        format!("{kind}-{}.json", self.id())
    }
    fn id(&self) -> &str {
        &self.quote.grant.reservation_id
    }
    fn publish(&self, kind: &str, q: &Quote) {
        write_document(
            &self.dir,
            &self.name(kind),
            &serde_json::to_vec(q).unwrap(),
            false,
        )
        .unwrap();
    }
    fn preview(&self, nominate: bool, maximum: i64) -> String {
        let summary = run(&self.dir, self.id(), nominate, false, None).unwrap();
        assert_eq!(summary["signed"], false);
        assert_eq!(summary["preview"], true);
        assert_eq!(summary["nomination"], nominate);
        assert_eq!(summary["maximum_mbp"], maximum);
        assert_eq!(summary["verified_at_acceptance"], 4);
        assert_eq!(summary["size_bytes"], self.quote.grant.size_bytes);
        for private in [
            self.id(),
            &self.quote.target.member_key,
            &self.quote.target.member_id,
            &self.trust.issuer_key,
            &self.quote.grant.edition_id,
        ] {
            assert!(!summary.to_string().contains(private));
        }
        summary["confirmation_sha256"].as_str().unwrap().to_owned()
    }
}

#[tokio::test]
async fn offer_requires_exact_scope_confirmation_and_never_overwrites() {
    let mut s = Setup::new(false);
    let confirmation = s.preview(false, 38);
    let output = s.dir.join(s.name("offer"));
    assert!(!output.exists());
    assert!(run(&s.dir, s.id(), false, true, Some(&confirmation)).is_err());
    write_document(&s.dir, "issuer.pk8", s.signer.pkcs8_der(), false).unwrap();
    assert!(run(&s.dir, s.id(), false, true, None).is_err());
    assert!(run(&s.dir, s.id(), false, false, Some(&confirmation)).is_err());
    assert!(run(&s.dir, s.id(), false, true, Some(&"ab".repeat(32))).is_err());
    s.trust.daily_mbp -= 1;
    fs::write(
        s.dir.join("reward-trust.json"),
        serde_json::to_vec(&s.trust).unwrap(),
    )
    .unwrap();
    assert!(run(&s.dir, s.id(), false, true, Some(&confirmation)).is_err());
    assert!(!output.exists());
    let fresh = s.preview(false, 38);
    assert_ne!(fresh, confirmation);
    let execute = || run(&s.dir, s.id(), false, true, Some(&fresh));
    assert_eq!(execute().unwrap()["replayed"], false);
    let bytes = fs::read(&output).unwrap();
    let offer: Offer = serde_json::from_slice(&bytes).unwrap();
    offer.verify().unwrap();
    let metadata = output.metadata().unwrap();
    assert_eq!(metadata.mode() & 0o077, 0);
    assert_eq!(execute().unwrap()["replayed"], true);
    assert_eq!(metadata.ino(), output.metadata().unwrap().ino());
    assert_eq!(fs::read(&output).unwrap(), bytes);
    fs::write(&output, b"incomplete").unwrap();
    assert!(execute().is_err());
    assert_eq!(fs::read(&output).unwrap(), b"incomplete");
}

#[tokio::test]
async fn final_quote_requires_prior_nomination_and_keeps_every_other_term() {
    let s = Setup::new(true);
    let first = s.preview(true, 38);
    let mut planned = s.quote.clone();
    planned.grant.bonus_limit_mbp = Some(3);
    planned.batch_plan_sha256 = Some("ab".repeat(32));
    s.publish("quote", &planned);
    assert!(run(&s.dir, s.id(), false, false, None).is_err());
    write_document(&s.dir, "issuer.pk8", s.signer.pkcs8_der(), false).unwrap();
    run(&s.dir, s.id(), true, true, Some(&first)).unwrap();
    let nomination = s.dir.join(s.name("nomination"));
    let full = fs::read(&nomination).unwrap();
    let digest = s.preview(false, 3);
    assert_ne!(first, digest);
    assert!(run(&s.dir, s.id(), false, true, Some(&first)).is_err());
    let input = s.dir.join(s.name("quote"));
    let output = s.dir.join(s.name("offer"));
    let mut changed = planned.clone();
    changed.grant.edition_id = "aa".repeat(32);
    fs::write(&input, serde_json::to_vec(&changed).unwrap()).unwrap();
    assert!(run(&s.dir, s.id(), false, false, None).is_err());
    fs::write(&input, serde_json::to_vec(&s.quote).unwrap()).unwrap();
    assert!(run(&s.dir, s.id(), false, false, None).is_err());
    fs::write(&input, serde_json::to_vec(&planned).unwrap()).unwrap();
    let mut invalid: Offer = serde_json::from_slice(&full).unwrap();
    invalid.issuer_signature = "invalid".into();
    fs::write(&nomination, serde_json::to_vec(&invalid).unwrap()).unwrap();
    assert!(run(&s.dir, s.id(), false, true, Some(&digest)).is_err());
    assert!(!output.exists());
    fs::write(&nomination, &full).unwrap();
    run(&s.dir, s.id(), false, true, Some(&digest)).unwrap();
    let signed: Offer = serde_json::from_slice(&fs::read(output).unwrap()).unwrap();
    signed.verify().unwrap();
    assert_eq!(signed.quote.grant.bonus_limit_mbp, Some(3));
    assert_eq!(fs::read(nomination).unwrap(), full);
}

#[tokio::test]
async fn expired_quotes_mixed_roles_and_wrong_key_stay_unsigned() {
    let s = Setup::new(false);
    let digest = s.preview(false, 38);
    let other = SwarmSigningKey::generate().unwrap();
    write_document(&s.dir, "issuer.pk8", other.pkcs8_der(), false).unwrap();
    assert!(run(&s.dir, s.id(), false, true, Some(&digest)).is_err());
    assert!(run(&s.dir, "../bad", false, false, None).is_err());
    let foreign = s.dir.join("authority.pk8");
    write_document(&s.dir, "authority.pk8", b"foreign", false).unwrap();
    assert!(run(&s.dir, s.id(), false, false, None).is_err());
    fs::remove_file(foreign).unwrap();
    let mut expired = s.quote.clone();
    expired.grant.accepted_at -= 30;
    expired.valid_until = expired.grant.accepted_at + 1;
    fs::write(
        s.dir.join(s.name("quote")),
        serde_json::to_vec(&expired).unwrap(),
    )
    .unwrap();
    assert!(run(&s.dir, s.id(), false, false, None).is_err());
    assert!(!s.dir.join(s.name("offer")).exists());
}

#[test]
fn only_scoped_funded_jobs_are_issued_and_replays_never_replace_a_job() {
    use super::job::run as issue;
    use monarr_swarm::rewards::assignment::{verify_job, Draft, Job};
    let s = Setup::new(false);
    let policy: Policy =
        serde_json::from_slice(&fs::read(s.dir.join("rewards-policy.json")).unwrap()).unwrap();
    let offer = s.quote.clone().issue(&s.signer).unwrap();
    let consent = offer.accept_for(&s.member, &s.trust, &policy).unwrap();
    let mut db = rusqlite::Connection::open_in_memory().unwrap();
    s.trust.initialize(&mut db).unwrap();
    let budget = s
        .trust
        .fund(&mut db, &policy, &consent, Some(&s.authority))
        .unwrap()
        .commitment
        .unwrap();
    let now = budget.committed_at;
    let id = Uuid::new_v4().simple().to_string();
    let draft = Draft {
        id: id.clone(),
        issued_at: now,
        expires_at: now + 120,
        endpoint: "127.0.0.1:49001".parse().unwrap(),
        observer_id: Uuid::new_v4().to_string(),
        observer_lease_id: Uuid::new_v4().to_string(),
        observer_key: SwarmSigningKey::generate().unwrap().public_key_b64(),
        witness_key: policy.terms.witness_keys[0].clone(),
        target: s.quote.target.clone(),
        governance_digest: "ab".repeat(32),
        revocation_delta_seq: 2,
        metainfo_sha256: "cc".repeat(32),
        manifest_sha256: Some("ac".repeat(32)),
        deadline_ms: 900,
        policy: policy.clone(),
        approval: s.quote.grant.clone(),
    };
    let prove =
        |request: &Draft| request.confirm_funding(&s.trust, &policy, &consent, &budget, now);
    let expected = prove(&draft).unwrap();
    let mut scope = s.trust.clone();
    scope.daily_mbp -= 1;
    assert!(draft
        .confirm_funding(&scope, &policy, &consent, &budget, now)
        .is_err());
    let mut damaged = budget.clone();
    damaged.maximum_mbp += 1;
    assert!(draft
        .confirm_funding(&s.trust, &policy, &consent, &damaged, now)
        .is_err());
    let unscoped = consent.offer.clone().accept(&s.member).unwrap();
    let mut prior = rusqlite::Connection::open_in_memory().unwrap();
    s.trust.initialize(&mut prior).unwrap();
    let old = s
        .trust
        .fund(&mut prior, &policy, &unscoped, Some(&s.authority))
        .unwrap()
        .commitment
        .unwrap();
    old.verify(&s.trust.authority_key, &unscoped).unwrap();
    let mut legacy = draft.clone();
    legacy.issued_at = old.committed_at;
    assert!(legacy
        .confirm_funding(&s.trust, &policy, &unscoped, &old, old.committed_at)
        .is_err());
    // Follow-up measurements outlive the acceptance window. The prior job
    // cannot be reused, even while the reservation still has time left.
    let mut later = draft.clone();
    later.id = Uuid::new_v4().simple().to_string();
    later.issued_at = s.quote.valid_until + 1;
    later.expires_at = later.issued_at + 120;
    assert!(draft
        .confirm_funding(&s.trust, &policy, &consent, &budget, later.issued_at)
        .is_err());
    assert!(prove(&later).is_err());
    assert!(later
        .confirm_funding(&s.trust, &policy, &consent, &budget, later.issued_at)
        .is_ok());
    assert!(later
        .confirm_funding(&s.trust, &policy, &consent, &budget, later.expires_at)
        .is_err());
    let mut changed = draft.clone();
    changed.target.lease_id = Uuid::new_v4().to_string();
    assert_ne!(prove(&changed).unwrap(), expected);
    changed.target.profile_id = SwarmSigningKey::generate().unwrap().public_key_b64();
    assert!(prove(&changed).is_err());
    let invalid: [fn(&mut Draft); 8] = [
        |d| d.approval.size_bytes += 1,
        |d| d.approval.verified_at_acceptance = 1,
        |d| d.witness_key = d.target.member_key.clone(),
        |d| d.issued_at -= 1,
        |d| d.manifest_sha256 = None,
        |d| d.expires_at = d.issued_at + 301,
        |d| d.observer_key = d.target.member_key.clone(),
        |d| d.policy.terms.member_daily_mbp += 1,
    ];
    for mutate in invalid {
        let mut altered = draft.clone();
        mutate(&mut altered);
        assert!(prove(&altered).is_err());
    }
    let draft_file = s.dir.join(format!("draft-{id}.json"));
    let output = s.dir.join(format!("job-{id}.json"));
    let save = |d: &Draft| fs::write(&draft_file, serde_json::to_vec(d).unwrap()).unwrap();
    write_document(
        &s.dir,
        &format!("draft-{id}.json"),
        &serde_json::to_vec(&draft).unwrap(),
        false,
    )
    .unwrap();
    write_document(
        &s.dir,
        &s.name("acceptance"),
        &serde_json::to_vec(&consent).unwrap(),
        false,
    )
    .unwrap();
    assert!(issue(&s.dir, &id, false, None).is_err());
    write_document(
        &s.dir,
        &s.name("commitment"),
        &serde_json::to_vec(&budget).unwrap(),
        false,
    )
    .unwrap();
    let preview = issue(&s.dir, &id, false, None).unwrap();
    assert_eq!(preview["confirmation_sha256"], expected);
    for private in [
        &id,
        &draft.target.profile_id,
        &draft.observer_id,
        &draft.endpoint.to_string(),
    ] {
        assert!(!preview.to_string().contains(private));
    }
    let execute = || issue(&s.dir, &id, true, Some(&expected));
    assert!(execute().is_err()); // preview held no signing key
    write_document(&s.dir, "issuer.pk8", s.signer.pkcs8_der(), false).unwrap();
    let mut rerouted = draft.clone();
    rerouted.endpoint.set_port(49002);
    save(&rerouted);
    assert!(execute().is_err());
    assert!(!output.exists());
    save(&draft);
    assert_eq!(execute().unwrap()["replayed"], false);
    let raw = fs::read(&output).unwrap();
    let inode = output.metadata().unwrap().ino();
    let job = Job::from_bounded_json(&raw).unwrap();
    verify_job(&job, &s.trust.swarm_id, &s.trust.issuer_key, now).unwrap();
    assert_eq!(execute().unwrap()["replayed"], true);
    // Reproduce process loss after the signed job was synced but before
    // its no-replace rename. Other unfinished jobs cannot stop recovery.
    let pending = s.dir.join(format!("pending-job-{id}.json"));
    fs::rename(&output, &pending).unwrap();
    let other = format!("pending-offer-{}.json", Uuid::new_v4().simple());
    write_document(&s.dir, &other, b"torn", false).unwrap();
    assert!(issue(&s.dir, &id, false, None).unwrap()["preview"]
        .as_bool()
        .unwrap());
    assert!(pending.exists() && !output.exists());
    // Even a fresh confirmation for a changed route cannot replace a
    // signature already staged for this ID.
    save(&rerouted);
    assert!(issue(&s.dir, &id, true, Some(&prove(&rerouted).unwrap())).is_err());
    assert!(!output.exists());
    assert!(fs::read(&pending).unwrap() == raw);
    save(&draft);
    assert_eq!(execute().unwrap()["replayed"], false);
    assert!(!pending.exists());
    assert_eq!(fs::read(s.dir.join(other)).unwrap(), b"torn");
    assert_eq!(output.metadata().unwrap().ino(), inode);
    save(&rerouted);
    assert!(issue(&s.dir, &id, true, Some(&prove(&rerouted).unwrap())).is_err());
    assert_eq!(output.metadata().unwrap().ino(), inode);
    assert!(fs::read(&output).unwrap() == raw);
    assert_eq!(s.trust.funding_statement(&mut db).unwrap().issued_mbp, 0);
}
