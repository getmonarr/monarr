//! Three separate private directories. Only the mailbox round trip is stubbed.
//! Acceptance records consent. Only the authority reserves future funding.
use super::*;
use crate::{
    allocation::{self, batch, write_document},
    auth::Auth,
    journal::{Journal, Result},
    review::offer,
    rewards::{Command, Rewards},
};
use chrono::Utc;
use monarr_swarm::rewards::allocation::funding::{
    batch::{Plan, Request},
    Acceptance, Commitment, Offer, Quote,
};
use serde_json::Value;
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Mutex,
};

fn deliver(dir: &Path, name: &str, value: &impl serde::Serialize) {
    write_document(dir, name, &serde_json::to_vec(value).unwrap(), false).unwrap();
}

struct Lab {
    swarm: SwarmModule,
    auth: Auth,
    journal: Mutex<Journal>,
    service: Rewards,
    issuer: PathBuf,
    authority: PathBuf,
    trust: Trust,
    f: Fixture,
    _temp: tempfile::TempDir,
}

impl Lab {
    async fn new(batch_only: bool) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let swarm = SwarmModule::new(
            SwarmConfig {
                enabled: true,
                data_dir: root.join("member"),
                auto_ingest: false,
                listen_addr: "127.0.0.1:0".to_owned(),
                ..Default::default()
            },
            EventBus::new(8),
        );
        let profile = swarm.paths().root();
        let issuer = root.join("issuer");
        let authority = root.join("authority");
        for dir in [profile, issuer.as_path(), authority.as_path()] {
            crate::local::check_dir(dir, crate::local::uid().unwrap(), true).unwrap();
        }
        let journal = Journal::open(profile).unwrap();
        let db = swarm.ensure_opened().await.unwrap().swarm_db().clone();
        let (auth, signing_key, ops) =
            crate::auth::consent_fixture_for_profile(profile, db, journal.profile()).await;
        let mut f = Fixture::new(signing_key, auth.authorize("reward").unwrap().into(), ops);
        let now = Utc::now().timestamp();
        f.policy.terms.valid_from = now - 60;
        f.policy.terms.expires_at = now + 7 * 86400;
        f.policy.signature = f.issuer.sign_b64(&f.policy.terms.signing_bytes().unwrap());
        f.grant.policy_digest = f.policy.terms.commitment().unwrap();
        f.grant.accepted_at = now;
        f.grant.qualified_at = now;
        f.grant.term_end = now + 3600;
        let trust = Trust {
            require_assignments: true,
            require_bound_review: true,
            funded_mbp: Some(if batch_only { 19 } else { 76 }),
            batch_only,
            ..trust(&f, 1000)
        };
        for dir in [profile, issuer.as_path(), authority.as_path()] {
            deliver(dir, "reward-trust.json", &trust);
            deliver(dir, "rewards-policy.json", &f.policy);
        }
        write_document(&issuer, "issuer.pk8", f.issuer.pkcs8_der(), false).unwrap();
        write_document(&authority, "authority.pk8", f.authority.pkcs8_der(), false).unwrap();
        allocation::run(&authority, None, true).unwrap();
        let service = Rewards::open(profile).unwrap();
        Self {
            swarm,
            auth,
            journal: Mutex::new(journal),
            service,
            issuer,
            authority,
            trust,
            f,
            _temp: temp,
        }
    }

    async fn verify_empty_wallet(self) {
        // The active login owns a database handle. Release it before the
        // offline audit shuts down the exclusive writer and reads the ledger.
        drop(self.auth);
        assert_eq!(ledger(&self.swarm).await, (0, 0, 0));
    }

    fn profile(&self) -> &Path {
        self.swarm.paths().root()
    }

    fn quote(&self) -> Quote {
        let grant = self.f.grant.clone();
        Quote {
            target: self.f.member.clone(),
            latest_qualification: grant.qualified_at,
            valid_until: grant.accepted_at + 600,
            grant,
            rate_mbp_per_hour: 38,
            batch_plan_sha256: None,
        }
    }

    fn issue(&self, q: &Quote, nominate: bool) -> Offer {
        let id = &q.grant.reservation_id;
        let (input, output) = if nominate {
            ("candidate", "nomination")
        } else {
            ("quote", "offer")
        };
        deliver(&self.issuer, &format!("{input}-{id}.json"), q);
        let preview = offer::run(&self.issuer, id, nominate, false, None).unwrap();
        let digest = preview["confirmation_sha256"].as_str().unwrap();
        offer::run(&self.issuer, id, nominate, true, Some(digest)).unwrap();
        let bytes = fs::read(self.issuer.join(format!("{output}-{id}.json"))).unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn execute(&self, cmd: Command) -> Result<Value> {
        self.service
            .execute(cmd, &self.auth, &self.swarm, &self.journal)
            .await
    }

    async fn preview(&self, id: &str) -> Result<Value> {
        self.execute(Command::Offer { id: id.into() }).await
    }

    async fn accept(&self, id: &str, token: &str) -> Result<Value> {
        self.execute(Command::Accept {
            id: id.into(),
            confirm: token.into(),
        })
        .await
    }

    async fn receipt(&self, id: &str) -> Result<Value> {
        self.execute(Command::Commitment { id: id.into() }).await
    }

    async fn approve(&self, id: &str, expected: i64) -> Acceptance {
        let path = self.profile().join(format!("acceptance-{id}.json"));
        let preview = self.preview(id).await.unwrap();
        assert_eq!(preview["ok"], true);
        for flag in ["accepted", "replayed", "expired", "committed"] {
            assert_eq!(preview[flag], false);
        }
        let terms = &preview["offer"];
        assert_eq!(terms["id"], id);
        assert_eq!(terms["maximum_mbp"], expected);
        assert_eq!(terms["rate_mbp_per_hour"], 38);
        assert_eq!(terms["batch"], self.trust.batch_only);
        assert_eq!(terms["limited"], expected < 38);
        let token = terms["confirmation_sha256"].as_str().unwrap();
        assert_eq!(token.len(), 64);
        assert!(!path.exists());
        let accepted = self.accept(id, token).await.unwrap();
        assert_eq!(accepted["accepted"], true);
        assert_eq!(accepted["committed"], false);
        assert_eq!(accepted["replayed"], false);
        let original = fs::read(&path).unwrap();
        let meta = path.metadata().unwrap();
        assert_eq!(meta.mode() & 0o777, 0o600);
        let replay = self.accept(id, token).await.unwrap();
        assert_eq!(replay["replayed"], true);
        assert_eq!(replay["accepted"], true);
        assert_eq!(meta.ino(), path.metadata().unwrap().ino());
        assert_eq!(
            meta.modified().unwrap(),
            path.metadata().unwrap().modified().unwrap()
        );
        assert_eq!(original, fs::read(&path).unwrap());
        let accepted: Acceptance = serde_json::from_slice(&original).unwrap();
        accepted.verify().unwrap();
        let scope = hex::encode(Sha256::digest(canonical_json_bytes(&self.trust).unwrap()));
        assert_eq!(accepted.scope_sha256, Some(scope));
        let mut altered = accepted.clone();
        altered.scope_sha256 = Some("aa".repeat(32));
        assert!(altered.verify().is_err());
        altered.scope_sha256 = None;
        assert!(altered.verify().is_err());
        accepted
    }

    async fn check_receipt(&self, accepted: &Acceptance, expected: i64) -> Commitment {
        let id = &accepted.offer.quote.grant.reservation_id;
        let name = format!("commitment-{id}.json");
        let bytes = fs::read(self.authority.join(&name)).unwrap();
        let commitment: Commitment = serde_json::from_slice(&bytes).unwrap();
        commitment
            .verify(&self.trust.authority_key, accepted)
            .unwrap();
        assert_eq!(commitment.maximum_mbp, expected);
        write_document(self.profile(), &name, &bytes, false).unwrap();
        // Receipts, unlike preview tokens, must survive a service restart.
        let result = Rewards::open(self.profile())
            .unwrap()
            .execute(
                Command::Commitment { id: id.clone() },
                &self.auth,
                &self.swarm,
                &self.journal,
            )
            .await
            .unwrap();
        assert_eq!(result["accepted"], true);
        assert_eq!(result["committed"], true);
        commitment
    }
}

#[tokio::test]
async fn authenticated_consent_binds_budget_and_receipts_cannot_be_swapped() {
    let lab = Lab::new(false).await;
    let mut quote = lab.quote();
    let first = quote.grant.reservation_id.clone();
    for i in 0..2 {
        if i == 1 {
            quote.grant.reservation_id = Uuid::new_v4().simple().to_string();
            quote.grant.edition_id = "12".repeat(32);
            quote.grant.generation = "13".repeat(32);
            quote.grant.info_hash_v1 = "14".repeat(20);
            quote.grant.pieces_root = "15".repeat(32);
        }
        let id = &quote.grant.reservation_id;
        let offer = lab.issue(&quote, false);
        deliver(lab.profile(), &format!("offer-{id}.json"), &offer);
        let accepted = lab.approve(id, 38).await;
        // Same issuer, authority and policy. Only the budget differs.
        let other = Trust {
            daily_mbp: 999,
            ..lab.trust.clone()
        };
        let mut db = Connection::open_in_memory().unwrap();
        other.initialize(&mut db).unwrap();
        assert!(other
            .fund(&mut db, &lab.f.policy, &accepted, Some(&lab.f.authority))
            .is_err());
        assert_eq!(other.funding_statement(&mut db).unwrap().committed_mbp, 0);
        deliver(&lab.authority, &format!("acceptance-{id}.json"), &accepted);
        allocation::fund(&lab.authority, id, true).unwrap();
        let receipt = lab.check_receipt(&accepted, 38).await;
        if i == 1 {
            let path = lab.profile().join(format!("commitment-{first}.json"));
            fs::write(path, serde_json::to_vec(&receipt).unwrap()).unwrap();
            assert!(lab.receipt(&first).await.is_err());
        }
    }
    let report = allocation::funding(&lab.authority).unwrap();
    assert_eq!(report["funding"]["committed_mbp"], 76);
    assert_eq!(report["funding"]["issued_mbp"], 0);
    lab.verify_empty_wallet().await;
}

#[tokio::test]
async fn batch_requires_a_new_issuer_signature_and_member_consent_to_the_reduced_maximum() {
    let lab = Lab::new(true).await;
    let candidate = lab.quote();
    let slot = &candidate.grant.reservation_id;
    let nomination = lab.issue(&candidate, true);
    let name = format!("offer-{slot}.json");
    deliver(lab.profile(), &name, &nomination);
    assert!(lab.preview(slot).await.is_err());
    assert!(!lab
        .profile()
        .join(format!("acceptance-{slot}.json"))
        .exists());

    let request = Request {
        id: Uuid::new_v4().simple().to_string(),
        policy: lab.f.policy.clone(),
        offers: vec![nomination],
    };
    let id = &request.id;
    deliver(&lab.authority, &format!("batch-{id}.json"), &request);
    batch::plan(&lab.authority, id, true).unwrap();
    let bytes = fs::read(lab.authority.join(format!("plan-{id}.json"))).unwrap();
    let plan: Plan = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(plan.requested_mbp, 38);
    assert_eq!(plan.allocated_mbp, 19);
    let final_offer = lab.issue(&plan.quotes[0], false);
    fs::write(
        lab.profile().join(name),
        serde_json::to_vec(&final_offer).unwrap(),
    )
    .unwrap();
    let accepted = lab.approve(slot, 19).await;
    assert_eq!(
        accepted.offer.quote.batch_plan_sha256,
        Some(plan.plan_sha256)
    );
    deliver(
        &lab.authority,
        &format!("acceptances-{id}.json"),
        &[&accepted],
    );
    batch::fund(&lab.authority, id, true).unwrap();
    lab.check_receipt(&accepted, 19).await;
    let report = allocation::funding(&lab.authority).unwrap();
    assert_eq!(report["funding"]["committed_mbp"], 19);
    assert_eq!(report["funding"]["issued_mbp"], 0);
    lab.verify_empty_wallet().await;
}

#[tokio::test]
async fn preview_is_bound_to_authenticated_profile_exact_terms_and_running_service() {
    let lab = Lab::new(false).await;
    let quote = lab.quote();
    let id = &quote.grant.reservation_id;
    let original = lab.issue(&quote, false);
    let name = format!("offer-{id}.json");
    let path = lab.profile().join(&name);
    let replace = |offer: &Offer| fs::write(&path, serde_json::to_vec(offer).unwrap()).unwrap();
    let mut forged = original.clone();
    forged.quote.valid_until -= 1;
    deliver(lab.profile(), &name, &forged);
    assert!(lab.preview(id).await.is_err());

    let mut foreign = quote.clone();
    foreign.target.lease_id = Uuid::new_v4().to_string();
    replace(&foreign.issue(&lab.f.issuer).unwrap());
    assert!(lab.preview(id).await.is_err());

    // The issuer cannot choose a more favorable network allowance for this
    // member. Its signed quote must match the witnessed subnet on this node.
    let mut wrong_network = quote.clone();
    wrong_network.grant.subnet_tag = "fe".repeat(32);
    replace(&wrong_network.issue(&lab.f.issuer).unwrap());
    assert!(lab.preview(id).await.is_err());

    replace(&original);
    let token = || async {
        let p = lab.preview(id).await.unwrap();
        p["offer"]["confirmation_sha256"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let confirm = token().await;
    let cold = Rewards::open(lab.profile()).unwrap();
    let cmd = Command::Accept {
        id: id.clone(),
        confirm,
    };
    assert!(cold
        .execute(cmd, &lab.auth, &lab.swarm, &lab.journal)
        .await
        .is_err());
    let stale = token().await;
    replace(&forged.quote.issue(&lab.f.issuer).unwrap());
    assert!(lab.accept(id, &stale).await.is_err());

    replace(&original);
    let stale = token().await;
    let pins = lab.profile().join("reward-trust.json");
    let changed = Trust {
        daily_mbp: 999,
        ..lab.trust.clone()
    };
    fs::write(&pins, serde_json::to_vec(&changed).unwrap()).unwrap();
    assert!(lab.accept(id, &stale).await.is_err());
    fs::write(&pins, serde_json::to_vec(&lab.trust).unwrap()).unwrap();
    let stale = token().await;
    fs::write(lab.profile().join("capmail.token"), b"mbx_changed").unwrap();
    assert!(lab.accept(id, &stale).await.is_err());
    assert!(!lab.profile().join(format!("acceptance-{id}.json")).exists());
    let report = allocation::funding(&lab.authority).unwrap();
    assert_eq!(report["funding"]["committed_mbp"], 0);
    lab.verify_empty_wallet().await;
}

#[tokio::test]
async fn offers_page_only_authenticated_terms_and_never_prepare_consent() {
    let lab = Lab::new(false).await;
    let page = |after| lab.execute(Command::Offers { after });
    assert_eq!(
        page(Some("bad".to_owned())).await.unwrap_err(),
        "invalid_cursor"
    );
    assert_eq!(page(None).await.unwrap()["offers"], serde_json::json!([]));
    let name = |n: u32| format!("offer-{n:032x}.json");
    let mut q = lab.quote();
    // Interleave invalid deliveries and another lease. Neither an early
    // invalid row nor the last hidden ID may occupy a visible result slot.
    for n in (1..=25).rev() {
        q.grant.reservation_id = format!("{n:032x}");
        let mut candidate = q.clone();
        if n == 1 {
            candidate.target.lease_id = Uuid::new_v4().to_string();
        }
        if n == 22 {
            candidate.grant.subnet_tag = "fe".repeat(32);
        }
        if n == 25 {
            candidate.grant.accepted_at -= 30;
            candidate.valid_until = candidate.grant.accepted_at + 1;
        }
        let mut issued = candidate.issue(&lab.f.issuer).unwrap();
        if n == 23 {
            issued.quote.valid_until -= 1;
        }
        deliver(lab.profile(), &name(n), &issued);
    }
    // A forged file with a different slot cannot override a legitimate row.
    deliver(lab.profile(), &name(26), &q.issue(&lab.f.issuer).unwrap());
    std::os::unix::fs::symlink(lab.profile().join(name(2)), lab.profile().join(name(27))).unwrap();
    let first = page(None).await.unwrap();
    let rows = first["offers"].as_array().unwrap();
    assert_eq!(rows.len(), 20);
    assert_eq!(first["next"], format!("{:032x}", 21));
    assert_eq!(first["transfer_started"], false);
    assert_eq!(first["posted"], false);
    for (i, row) in rows.iter().enumerate() {
        assert_eq!(row["offer"]["id"], format!("{:032x}", i + 2));
        assert_eq!(row["accepted"], false);
        assert_eq!(row["offer"]["maximum_mbp"], 38);
    }
    let text = first.to_string();
    for field in [
        "confirmation_sha256",
        "member_id",
        "issuer_key",
        "member_key",
        "profile_id",
        "subnet_tag",
        "lease_id",
        "signature",
    ] {
        assert!(!text.contains(field), "{field}");
    }
    let id = format!("{:032x}", 24);
    let next = page(Some(format!("{:032x}", 21))).await.unwrap();
    assert_eq!(next["offers"].as_array().unwrap().len(), 1);
    assert!(next["next"].is_null());
    assert_eq!(next["offers"][0]["offer"]["id"], id);
    assert!(lab.accept(&id, &"a".repeat(64)).await.is_err());
    let token = lab.preview(&id).await.unwrap()["offer"]["confirmation_sha256"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(page(Some(format!("{:032x}", 21))).await.unwrap(), next);
    assert_eq!(lab.accept(&id, &token).await.unwrap()["accepted"], true);
    let signed = page(Some(format!("{:032x}", 21))).await.unwrap();
    assert_eq!(signed["offers"][0]["accepted"], true);
    assert_eq!(signed["offers"][0]["committed"], false);
    assert!(!signed.to_string().contains(&token));
    assert_eq!(
        allocation::funding(&lab.authority).unwrap()["funding"]["committed_mbp"],
        0
    );
    lab.verify_empty_wallet().await;
}
