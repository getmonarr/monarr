//! HTTPS test using a real issuer and a slightly faster synthetic coordinator.
use super::*;
use monarr_swarm::profile_issue::{sign_request, Permit};
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::time::{sleep, timeout, Duration as Wait};

impl Fixture {
    fn future_request(&self, seconds: i64) -> (Value, i64) {
        let mut lease = self.lease.clone();
        let at = Utc::now().timestamp() + seconds;
        lease.issued_at = DateTime::from_timestamp(at, 0).unwrap();
        let panel = &self.roster;
        lease
            .sign_witnesses(&[&panel[2], &panel[3], &panel[4]])
            .unwrap();
        let value = sign_request(
            &self.member,
            &lease.swarm_id_hex,
            &lease.member_cert_id.to_string(),
            0,
            &lease.encode().unwrap(),
            &self.request["membership"],
            lease.issued_at,
        )
        .unwrap();
        (value, at)
    }
}

#[tokio::test]
async fn slow_profile_issuer_waits_for_signed_start_and_rechecks_consent() {
    let remaining = 86400 - Utc::now().timestamp().rem_euclid(86400);
    if remaining < 30 {
        sleep(Wait::from_secs(remaining as u64 + 1)).await;
    }
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("authority");
    let fixture = prepare(&dir, &temp.path().join("bundle"));
    let token = Uuid::new_v4().simple().to_string();
    let mut policy = fixture.policy.clone();
    policy["mailbox"] = json!(MAIL);
    policy["expires_at"] = json!(fixture.lease.expires_at.timestamp() + 30);
    let policy_file = dir.join("policy.json");
    private(&policy_file, &serde_json::to_vec(&policy).unwrap());
    let config = json!({
        "swarm_id":fixture.lease.swarm_id_hex, "member_id":fixture.lease.member_cert_id,
        "node_pubkey_b64":fixture.member.public_key_b64(), "governance_generation":0, "token":token
    });
    private(
        &dir.join("config.json"),
        &serde_json::to_vec(&config).unwrap(),
    );
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
    let cert = rcgen::CertificateParams::new(vec!["127.0.0.1".into()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    private(&dir.join("key.der"), &key.serialize_der());
    private(&dir.join("cert.der"), cert.der());
    let mut server = tokio::process::Command::new(env!("CARGO_BIN_EXE_mycelium-renewald"))
        .args(["--role", "profile-issuer", "--credentials"])
        .arg(&dir)
        .args(["--listen", "127.0.0.1:0"])
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reply = BufReader::new(server.stdout.take().unwrap()).lines();
    let ready = timeout(Wait::from_secs(30), reply.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let address = ready.strip_prefix("ready ").unwrap();
    assert!(address.starts_with("127.0.0.1:"));
    let client = reqwest::Client::builder()
        .no_proxy()
        .add_root_certificate(reqwest::Certificate::from_der(cert.der()).unwrap())
        .timeout(Wait::from_secs(7))
        .build()
        .unwrap();
    let send = |body: &Value| {
        client
            .post(format!("https://{address}/profile"))
            .bearer_auth(&token)
            .json(body)
            .send()
    };
    let journal = || {
        let data: Value =
            serde_json::from_slice(&fs::read(dir.join("nonces.json")).unwrap()).unwrap();
        data["nonces"].clone()
    };
    let (too_early, _) = fixture.future_request(12);
    assert_eq!(send(&too_early).await.unwrap().status(), 403);
    let (mut invalid, _) = fixture.future_request(3);
    invalid["payload"]["nonce"] = json!(Uuid::new_v4());
    assert_eq!(
        timeout(Wait::from_secs(1), send(&invalid))
            .await
            .unwrap()
            .unwrap()
            .status(),
        403
    );

    let (request, start) = fixture.future_request(3);
    let pending = tokio::spawn(send(&request));
    sleep(Wait::from_millis(200)).await;
    assert!(Utc::now().timestamp() < start);
    assert_eq!(journal(), json!({}));
    assert!(
        !pending.is_finished(),
        "the issuer immediately refused a still-future start"
    );
    let res = pending.await.unwrap().unwrap();
    assert_eq!(res.status(), 200);
    assert!(Utc::now().timestamp() >= start);
    let body: Value = res.json().await.unwrap();
    let permit: Permit = serde_json::from_value(body["transport_permit"].clone()).unwrap();
    permit
        .verify(
            &fixture.issuer.public_key_b64(),
            &fixture.lease.swarm_id_hex,
        )
        .unwrap();
    assert!(body["transport_permit"]["issued_at"].as_i64().unwrap() >= start);
    assert_eq!(
        body["access"]["payload"]["lease_id"],
        fixture.lease.lease_id.to_string()
    );
    let committed = journal();
    assert_eq!(committed.as_object().unwrap().len(), 1);
    assert!(
        committed[request["payload"]["nonce"].as_str().unwrap()]
            .as_i64()
            .unwrap()
            >= start
    );
    assert_eq!(send(&request).await.unwrap().status(), 403);

    let (request, start) = fixture.future_request(3);
    let pending = tokio::spawn(send(&request));
    sleep(Wait::from_millis(200)).await;
    assert!(Utc::now().timestamp() < start && !pending.is_finished());
    fs::rename(&policy_file, dir.join("withdrawn")).unwrap();
    assert_eq!(pending.await.unwrap().unwrap().status(), 403);
    assert_eq!(journal(), committed);
    server.kill().await.unwrap();
}
