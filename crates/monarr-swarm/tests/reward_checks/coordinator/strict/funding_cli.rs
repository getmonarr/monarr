//! Offline CLI previews, durable rescue commitments and explicit cutoffs.
use super::*;
use crate::allocation::{close, fund, funding, run};
use chrono::Utc;
use monarr_swarm::rewards::allocation::funding::{Acceptance, Commitment, Quote};
use serde_json::json;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

const DAY: i64 = 86_400;

fn write(path: &Path, bytes: &[u8]) {
    let mut file = crate::local::private_file(path, true).unwrap();
    file.set_len(0).unwrap();
    file.write_all(bytes).unwrap();
}

fn setup(root: &Path, f: &mut Fixture) -> (PathBuf, Trust, Acceptance) {
    let dir = root.join("authority");
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    let member_key = SwarmSigningKey::generate().unwrap();
    f.member.member_key = member_key.public_key_b64();
    f.grant.member_key = f.member.member_key.clone();
    let now = Utc::now().timestamp();
    f.policy.terms.valid_from = now - 60;
    f.policy.terms.expires_at = now + 12 * DAY;
    f.policy.signature = f.issuer.sign_b64(&f.policy.terms.signing_bytes().unwrap());
    f.grant.policy_digest = f.policy.terms.commitment().unwrap();
    f.grant.accepted_at = now;
    f.grant.qualified_at = now;
    f.grant.term_end = now + 7 * DAY;
    let strict = Trust {
        require_assignments: true,
        require_bound_review: true,
        funded_mbp: Some(6384),
        ..trust(f, 1000)
    };
    let acceptance = Quote {
        target: f.member.clone(),
        grant: f.grant.clone(),
        latest_qualification: now,
        batch_plan_sha256: None,
        valid_until: now + 90,
        rate_mbp_per_hour: 38,
    }
    .issue(&f.issuer)
    .unwrap()
    .accept(&member_key)
    .unwrap();
    write(
        &dir.join("reward-trust.json"),
        &serde_json::to_vec(&strict).unwrap(),
    );
    write(
        &dir.join("rewards-policy.json"),
        &serde_json::to_vec(&f.policy).unwrap(),
    );
    write(
        &dir.join(format!("acceptance-{}.json", f.grant.reservation_id)),
        &serde_json::to_vec(&acceptance).unwrap(),
    );
    assert_eq!(run(&dir, None, true).unwrap()["initialized"], true);
    (dir, strict, acceptance)
}

#[tokio::test]
async fn funding_cli_recovers_exact_commitment_and_closes_without_wallet_entries() {
    let (temp, swarm, mut f) = fixture().await;
    let (dir, strict, acceptance) = setup(temp.path(), &mut f);
    let id = &f.grant.reservation_id;
    let key = dir.join("authority.pk8");
    let output = dir.join(format!("commitment-{id}.json"));
    let db = dir.join("allocations.sqlite");
    let before = fs::read(&db).unwrap();
    assert_eq!(
        fund(&dir, id, false).unwrap(),
        json!({
            "ok":true, "preview":true, "funded":false, "replayed":false,
            "rate_mbp_per_hour":38, "maximum_mbp":6384
        })
    );
    assert!(fund(&dir, id, true).is_err());
    assert!(!output.exists());
    assert_eq!(funding(&dir).unwrap()["funding"]["offers"], 0);
    assert_eq!(fs::read(&db).unwrap(), before);

    write(&key, f.authority.pkcs8_der());
    assert_eq!(
        fund(&dir, id, true).unwrap(),
        json!({
            "ok":true, "preview":false, "funded":true, "replayed":false,
            "rate_mbp_per_hour":38, "maximum_mbp":6384
        })
    );
    let original = fs::read(&output).unwrap();
    let commitment: Commitment = serde_json::from_slice(&original).unwrap();
    commitment
        .verify(&strict.authority_key, &acceptance)
        .unwrap();
    assert_eq!(
        commitment.scope_sha256,
        hex::encode(Sha256::digest(canonical_json_bytes(&strict).unwrap()))
    );
    assert!(commitment.verify(&strict.issuer_key, &acceptance).is_err());
    assert!(!std::str::from_utf8(&original)
        .unwrap()
        .contains(&f.member.member_key));
    assert_eq!(
        fs::metadata(&output).unwrap().permissions().mode() & 0o777,
        0o600
    );
    fs::rename(&output, dir.join("lost.json")).unwrap();
    let check = fund(&dir, id, false).unwrap();
    assert_eq!(check["funded"], true);
    assert_eq!(check["replayed"], true);
    assert!(!output.exists());
    assert_eq!(fund(&dir, id, true).unwrap()["replayed"], true);
    assert_eq!(fs::read(&output).unwrap(), original);
    let statement = funding(&dir).unwrap();
    assert_eq!(statement["funding"]["offers"], 1);
    assert_eq!(statement["funding"]["committed_mbp"], 6384);
    assert_eq!(statement["funding"]["issued_mbp"], 0);
    assert_eq!(statement["funding"]["available_mbp"], 0);

    // A recovery protects the first day. A subsequent explicit stop wins.
    let mut prior = f.grant.term_end;
    for recovered in [true, false] {
        let saved_key = dir.join("offline.pk8");
        fs::rename(&key, &saved_key).unwrap();
        let before = fs::read(&db).unwrap();
        let preview = close(&dir, id, recovered, false).unwrap();
        assert_eq!(preview["closed"], false);
        assert_eq!(preview["preview"], true);
        assert!(close(&dir, id, recovered, true).is_err());
        assert_eq!(fs::read(&db).unwrap(), before);
        fs::rename(&saved_key, &key).unwrap();
        let result = close(&dir, id, recovered, true).unwrap();
        assert_eq!(result["closed"], true);
        assert_eq!(result["replayed"], false);
        let cutoff = result["cutoff"].as_i64().unwrap();
        assert!((f.grant.qualified_at..prior).contains(&cutoff));
        assert_eq!(cutoff >= f.grant.qualified_at + DAY, recovered);
        prior = cutoff;
        let replay = close(&dir, id, recovered, true).unwrap();
        assert_eq!(replay["replayed"], true);
        assert_eq!(replay["cutoff"], cutoff);
    }
    let recovered = close(&dir, id, true, true).unwrap();
    assert_eq!(recovered["cutoff"], prior);
    assert_eq!(recovered["replayed"], true);
    let stopped = fund(&dir, id, true).unwrap();
    assert_eq!(stopped["funded"], false);
    assert_eq!(stopped["replayed"], true);
    assert_eq!(funding(&dir).unwrap()["funding"]["issued_mbp"], 0);
    assert_eq!(ledger(&swarm).await, (0, 0, 0));
}

#[tokio::test]
async fn funding_cli_rejects_altered_consent_scope_and_conflicting_output() {
    let (temp, swarm, mut f) = fixture().await;
    let (dir, strict, acceptance) = setup(temp.path(), &mut f);
    let id = &f.grant.reservation_id;
    let input = dir.join(format!("acceptance-{id}.json"));
    let output = dir.join(format!("commitment-{id}.json"));
    let scope = dir.join("reward-trust.json");
    write(&dir.join("authority.pk8"), f.authority.pkcs8_der());
    let valid = serde_json::to_vec(&acceptance).unwrap();
    let mut changed = acceptance.clone();
    changed.offer.quote.grant.edition_id = "fe".repeat(32);
    let forged = serde_json::to_vec(&changed).unwrap();
    let mut wrong_member = acceptance;
    wrong_member.member_signature = wrong_member.offer.issuer_signature.clone();
    let mut oversized = valid.clone();
    oversized.resize(32 * 1024 + 1, b' ');
    let wrong_id = Uuid::new_v4().simple().to_string();
    write(&dir.join(format!("acceptance-{wrong_id}.json")), &valid);
    for execute in [false, true] {
        assert!(fund(&dir, &wrong_id, execute).is_err());
    }
    for bytes in [
        &forged,
        &serde_json::to_vec(&wrong_member).unwrap(),
        &oversized,
    ] {
        write(&input, bytes);
        for execute in [false, true] {
            assert!(fund(&dir, id, execute).is_err());
        }
    }
    assert!(!output.exists());
    assert_eq!(funding(&dir).unwrap()["funding"]["offers"], 0);
    write(&input, &valid);
    fund(&dir, id, true).unwrap();
    let original = fs::read(&output).unwrap();
    write(&input, &forged);
    assert!(fund(&dir, id, true).is_err());
    write(&input, &valid);
    for limit in [None, Some(6385)] {
        let changed = Trust {
            funded_mbp: limit,
            ..strict.clone()
        };
        write(&scope, &serde_json::to_vec(&changed).unwrap());
        assert!(funding(&dir).is_err());
        for execute in [false, true] {
            assert!(fund(&dir, id, execute).is_err());
            assert!(close(&dir, id, false, execute).is_err());
        }
    }
    write(&scope, &serde_json::to_vec(&strict).unwrap());
    assert_eq!(fs::read(&output).unwrap(), original);
    write(&output, b"partial");
    assert!(fund(&dir, id, true).is_err());
    assert_eq!(fs::read(&output).unwrap(), b"partial");
    assert_eq!(funding(&dir).unwrap()["funding"]["offers"], 1);
    assert_eq!(ledger(&swarm).await, (0, 0, 0));
}

#[tokio::test]
async fn reviewed_interval_without_an_advance_hold_never_spends() {
    let (_temp, swarm, f) = fixture().await;
    let (mut strict, decision, pair, legacy) = evidence(&f, 0);
    strict.funded_mbp = Some(100);
    let review = strict
        .prepare_review(
            &f.policy,
            &decision,
            &pair,
            &legacy.award.opening,
            &legacy.award.closing,
            Some(&f.issuer),
        )
        .unwrap()
        .unwrap();
    let mut db = Connection::open_in_memory().unwrap();
    strict.initialize(&mut db).unwrap();
    for signer in [None, Some(&f.authority)] {
        assert_eq!(
            strict
                .reserve_with_assignments(&mut db, &f.policy, &review, Some(&pair), signer)
                .err(),
            Some("reward_funding_held")
        );
    }
    let report = strict.funding_statement(&mut db).unwrap();
    assert_eq!(
        (report.offers, report.issued_mbp, report.available_mbp),
        (0, 0, 100)
    );
    assert_eq!(ledger(&swarm).await, (0, 0, 0));
}
