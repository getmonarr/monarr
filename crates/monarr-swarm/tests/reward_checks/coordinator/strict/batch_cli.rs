//! Exercise the private CLI files with two members competing for one budget.
use super::*;
use crate::allocation::{batch, funding, run};
use chrono::Utc;
use monarr_swarm::rewards::allocation::funding::{batch::Request, Acceptance, Commitment, Quote};
use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

fn write(path: &Path, bytes: &[u8]) {
    let mut file = crate::local::private_file(path, true).unwrap();
    file.set_len(0).unwrap();
    file.write_all(bytes).unwrap();
}

fn setup(root: &Path, f: &mut Fixture) -> (PathBuf, Request, Vec<SwarmSigningKey>) {
    let dir = root.canonicalize().unwrap().join("authority");
    crate::local::check_dir(&dir, crate::local::uid().unwrap(), true).unwrap();
    let now = Utc::now().timestamp();
    f.policy.terms.valid_from = now - 60;
    f.policy.terms.expires_at = now + 12 * 86400;
    f.policy.signature = f.issuer.sign_b64(&f.policy.terms.signing_bytes().unwrap());
    f.grant.policy_digest = f.policy.terms.commitment().unwrap();
    f.grant.accepted_at = now;
    f.grant.qualified_at = now;
    f.grant.term_end = now + 7 * 86400;
    let strict = Trust {
        require_assignments: true,
        require_bound_review: true,
        funded_mbp: Some(6384),
        batch_only: true,
        ..trust(f, 3000)
    };
    let mut request = Request {
        id: Uuid::new_v4().simple().to_string(),
        policy: f.policy.clone(),
        offers: vec![],
    };
    let mut members = Vec::new();
    for _ in 0..2 {
        let signer = SwarmSigningKey::generate().unwrap();
        let target = Member {
            member_id: Uuid::new_v4().to_string(),
            lease_id: Uuid::new_v4().to_string(),
            profile_id: SwarmSigningKey::generate().unwrap().public_key_b64(),
            member_key: signer.public_key_b64(),
            ..f.member.clone()
        };
        let mut grant = f.grant.clone();
        grant.member_key = target.member_key.clone();
        grant.member_id = target.member_id.clone();
        grant.reservation_id = Uuid::new_v4().simple().to_string();
        let quote = Quote {
            target,
            grant,
            latest_qualification: now,
            valid_until: now + 300,
            rate_mbp_per_hour: 38,
            batch_plan_sha256: None,
        };
        request.offers.push(quote.issue(&f.issuer).unwrap());
        members.push(signer);
    }
    write(
        &dir.join("reward-trust.json"),
        &serde_json::to_vec(&strict).unwrap(),
    );
    write(
        &dir.join(format!("batch-{}.json", request.id)),
        &serde_json::to_vec(&request).unwrap(),
    );
    assert_eq!(run(&dir, None, true).unwrap()["initialized"], true);
    (dir, request, members)
}

fn accept(dir: &Path, id: &str, f: &Fixture, members: &[SwarmSigningKey]) -> Vec<Acceptance> {
    let path = dir.join(format!("plan-{id}.json"));
    assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o600);
    let plan: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(plan["omitted"], json!([]));
    let quotes: Vec<Quote> = serde_json::from_value(plan["quotes"].clone()).unwrap();
    assert_eq!(quotes.len(), 2);
    assert!(quotes[0].batch_plan_sha256.is_some());
    assert_eq!(quotes[0].batch_plan_sha256, quotes[1].batch_plan_sha256);
    quotes
        .into_iter()
        .map(|quote| {
            // Keep the service rate. Both members consent to a smaller maximum.
            assert_eq!(quote.rate_mbp_per_hour, 38);
            assert_eq!(quote.grant.bonus_limit_mbp, Some(3192));
            let key = members
                .iter()
                .find(|k| k.public_key_b64() == quote.target.member_key)
                .unwrap();
            quote.issue(&f.issuer).unwrap().accept(key).unwrap()
        })
        .collect()
}

#[tokio::test]
async fn batch_cli_plans_without_key_and_recovers_partial_delivery_without_double_funding() {
    let (temp, swarm, mut f) = fixture().await;
    let (dir, request, members) = setup(temp.path(), &mut f);
    let id = &request.id;
    let db = dir.join("allocations.sqlite");
    let before = fs::read(&db).unwrap();
    let path = dir.join(format!("plan-{id}.json"));
    let mut totals = json!({
        "ok":true, "preview":true, "round":1, "requests":2, "funded_offers":2,
        "requested_mbp":12768, "allocated_mbp":6384
    });
    assert_eq!(batch::plan(&dir, id, false).unwrap(), totals);
    assert!(!path.exists());
    totals["preview"] = false.into();
    assert_eq!(batch::plan(&dir, id, true).unwrap(), totals);
    let ino = path.metadata().unwrap().ino();
    assert_eq!(batch::plan(&dir, id, true).unwrap(), totals);
    assert_eq!(ino, path.metadata().unwrap().ino());
    let accepted = accept(&dir, id, &f, &members);
    write(
        &dir.join(format!("acceptances-{id}.json")),
        &serde_json::to_vec(&accepted).unwrap(),
    );
    let outputs = accepted
        .iter()
        .map(|a| {
            dir.join(format!(
                "commitment-{}.json",
                a.offer.quote.grant.reservation_id
            ))
        })
        .collect::<Vec<_>>();
    totals["preview"] = true.into();
    totals["replayed"] = false.into();
    assert_eq!(batch::fund(&dir, id, false).unwrap(), totals);
    assert!(batch::fund(&dir, id, true).is_err());
    assert!(outputs.iter().all(|p| !p.exists()));
    assert_eq!(fs::read(&db).unwrap(), before);

    write(&dir.join("authority.pk8"), f.authority.pkcs8_der());
    totals["preview"] = false.into();
    assert_eq!(batch::fund(&dir, id, true).unwrap(), totals);
    let mut originals = vec![];
    for (output, acceptance) in outputs.iter().zip(&accepted) {
        assert_eq!(output.metadata().unwrap().mode() & 0o777, 0o600);
        let bytes = fs::read(output).unwrap();
        let commitment: Commitment = serde_json::from_slice(&bytes).unwrap();
        commitment
            .verify(&f.authority.public_key_b64(), acceptance)
            .unwrap();
        assert_eq!(commitment.maximum_mbp, 3192);
        originals.push(bytes);
    }
    let journal = fs::read(&db).unwrap();
    fs::rename(&outputs[0], dir.join("undelivered")).unwrap();
    totals["preview"] = true.into();
    totals["replayed"] = true.into();
    assert_eq!(batch::fund(&dir, id, false).unwrap(), totals);
    assert!(!outputs[0].exists());
    totals["preview"] = false.into();
    assert_eq!(batch::fund(&dir, id, true).unwrap(), totals);
    for (output, original) in outputs.iter().zip(&originals) {
        assert_eq!(&fs::read(output).unwrap(), original);
    }
    assert_eq!(fs::read(&db).unwrap(), journal);
    let report = funding(&dir).unwrap();
    assert_eq!(report["funding"]["offers"], 2);
    assert_eq!(report["funding"]["committed_mbp"], 6384);
    assert_eq!(report["funding"]["available_mbp"], 0);
    assert_eq!(report["funding"]["issued_mbp"], 0);
    assert_eq!(ledger(&swarm).await, (0, 0, 0));
}

#[tokio::test]
async fn batch_cli_requires_matching_private_request_and_consent_from_every_member() {
    let (temp, swarm, mut f) = fixture().await;
    let (dir, request, members) = setup(temp.path(), &mut f);
    let id = &request.id;
    let db = dir.join("allocations.sqlite");
    let before = fs::read(&db).unwrap();
    let input = dir.join(format!("batch-{id}.json"));
    let original = fs::read(&input).unwrap();
    let other = Uuid::new_v4().simple().to_string();
    write(&dir.join(format!("batch-{other}.json")), &original);
    let oversized = |mut bytes: Vec<u8>| {
        bytes.resize(512 * 1024 + 1, b' ');
        bytes
    };
    write(&input, &oversized(original.clone()));
    for bad in [&other, id] {
        for execute in [false, true] {
            assert!(batch::plan(&dir, bad, execute).is_err());
        }
        assert!(!dir.join(format!("plan-{bad}.json")).exists());
    }
    write(&input, &original);
    batch::plan(&dir, id, true).unwrap();
    let accepted = accept(&dir, id, &f, &members);
    write(&dir.join("authority.pk8"), f.authority.pkcs8_der());
    let path = dir.join(format!("acceptances-{id}.json"));
    let mut swapped = accepted.clone();
    swapped[1].member_signature = accepted[0].member_signature.clone();
    for bytes in [
        serde_json::to_vec(&accepted[..1]).unwrap(),
        serde_json::to_vec(&swapped).unwrap(),
        oversized(serde_json::to_vec(&accepted).unwrap()),
    ] {
        write(&path, &bytes);
        for execute in [false, true] {
            assert!(batch::fund(&dir, id, execute).is_err());
        }
    }
    for a in &accepted {
        assert!(!dir
            .join(format!(
                "commitment-{}.json",
                a.offer.quote.grant.reservation_id
            ))
            .exists());
    }
    assert_eq!(fs::read(&db).unwrap(), before);
    assert_eq!(funding(&dir).unwrap()["funding"]["offers"], 0);
    assert_eq!(ledger(&swarm).await, (0, 0, 0));
}
