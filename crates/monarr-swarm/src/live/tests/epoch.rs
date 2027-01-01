use super::*;
use reqwest::header::{HeaderMap, HeaderValue};

const HEADER: &str = "x-mycelium-epoch";

#[test]
fn epoch_hint_requires_one_canonical_value_and_a_pinned_poll() {
    let mut source = Source {
        url: "https://coordinator.test/governance",
        token: "fixture",
        sync_governance: true,
        tls_root_der: Some("fixture"),
    };
    let mut headers = HeaderMap::new();
    assert!(source.epoch_hint(&headers).is_none());
    for bad in [
        "",
        "0",
        "1.",
        ".1",
        "1.1.1",
        "1.-1",
        "+1.2",
        "1.+2",
        "01.2",
        "1.02",
        "1.2,1.3",
        "1. 2",
        "18446744073709551616.1",
        "1.4294967296",
    ] {
        headers.insert(HEADER, HeaderValue::from_str(bad).unwrap());
        assert!(source.epoch_hint(&headers).is_none(), "{bad}");
    }
    headers.insert(HEADER, HeaderValue::from_bytes(b"1.\xff").unwrap());
    assert!(source.epoch_hint(&headers).is_none());
    headers.insert(
        HEADER,
        HeaderValue::from_static("18446744073709551615.4294967295"),
    );
    assert!(source.epoch_hint(&headers).is_some());
    headers.append(HEADER, HeaderValue::from_static("1.2"));
    assert!(source.epoch_hint(&headers).is_none());
    headers.insert(HEADER, HeaderValue::from_static("1.2"));
    source.tls_root_der = None;
    assert!(source.epoch_hint(&headers).is_none());
    source.tls_root_der = Some("fixture");
    source.sync_governance = false;
    assert!(source.epoch_hint(&headers).is_none());
    source.sync_governance = true;
    source.url = "https://coordinator.test/renew";
    assert!(source.epoch_hint(&headers).is_none());
}

#[test]
fn epoch_hint_must_advance_the_installed_revision_on_the_current_utc_day() {
    let now = DateTime::from_timestamp(21_000 * 86_400 + 60, 0).unwrap();
    let lab = renewal::tests::Lab::for_member(now, None);
    let grant = lab.grant(now, &lab.epoch(now, 2));
    let lease = SecretString::new(grant["lease"].as_str().unwrap());
    let source = Source {
        url: "https://coordinator.test/governance",
        token: "fixture",
        sync_governance: true,
        tls_root_der: Some("fixture"),
    };
    for (value, advances) in [
        ("20999.3", false),
        ("21000.1", false),
        ("21000.2", false),
        ("21000.3", true),
        ("21000.4294967295", true),
        ("21001.3", false),
    ] {
        let mut headers = HeaderMap::new();
        headers.insert(HEADER, HeaderValue::from_static(value));
        let hint = source.epoch_hint(&headers).unwrap();
        assert_eq!(hint.advances(Some(&lease), now), advances);
        assert!(!hint.advances(Some(&lease), now + chrono::Duration::days(1)));
        assert!(!hint.advances(None, now));
        assert!(!hint.advances(Some(&SecretString::new("invalid")), now));
    }
}

#[tokio::test]
async fn pinned_epoch_hint_only_triggers_full_renewal_and_preserves_a_current_grant() {
    let dir = tempfile::tempdir().unwrap();
    let m = module(dir.path());
    let backend = m.ensure_opened().await.unwrap();
    let store = Store {
        swarm: backend.swarm_db(),
        db: &Database::open(&dir.path().join("vault.db")).unwrap(),
        vault: &SecretVault::ephemeral(),
    };
    let (key, body) = renewal::tests::enrolled(store.swarm).await;
    put(&store, NODE, key.expose_secret()).await;
    let cancel = CancellationToken::new();
    let initial = exchange(&m, &store, &cancel, &body, async {}).await;
    let active = backend.live_transport_arc().unwrap();
    let lease = store.read(LEASE).await.unwrap().unwrap();
    let psk = store.read(PSK).await.unwrap().unwrap();
    let current = SwarmStandingLease::decode(lease.expose_secret()).unwrap();
    let day = current.operational_epoch_day;
    let revision = current.operational_epoch_rev;
    let newer = format!("{day}.{}", revision + 1);
    for (hint, history, expected) in [
        (None, json!([]), "current"),
        (Some(format!("{day}.{revision}")), json!([]), "current"),
        (Some(format!("{}.99", day + 1)), json!([]), "current"),
        (Some(format!("{day}.+9")), json!([]), "current"),
        (Some(newer.clone()), json!([{}]), "governance_rejected"),
        (Some(newer), json!([]), "issuer_unavailable"),
    ] {
        let view = one_reply(
            &body,
            Some(&history),
            hint.as_deref(),
            async {},
            async |config| {
                put(&store, SOURCE, &config.to_string()).await;
                run(&m, &store, &cancel).await
            },
        )
        .await;
        let status = &view["membership_renewal"];
        assert_eq!(status["state"], expected);
        assert_eq!(status["transport_ready"], true);
        assert_eq!(status["transport_epoch_day"], day);
        assert_eq!(status["transport_epoch_revision"], revision);
        assert_eq!(status["transport_governance_generation"], 0);
        if expected != "issuer_unavailable" {
            assert_eq!(
                status["last_attempt"],
                initial["membership_renewal"]["last_attempt"]
            );
        }
        assert!(Arc::ptr_eq(&active, &backend.live_transport_arc().unwrap()));
        assert!(store.read(PENDING).await.unwrap().is_none());
        assert!(store.read(LEASE).await.unwrap().as_ref() == Some(&lease));
        assert!(store.read(PSK).await.unwrap().as_ref() == Some(&psk));
    }
    cancel.cancel();
}

#[cfg(unix)]
#[tokio::test]
async fn standalone_hint_does_not_withdraw_or_install_without_signed_renewal() {
    let dir = tempfile::tempdir().unwrap();
    let m = module(dir.path());
    let backend = m.ensure_opened().await.unwrap();
    let db = backend.swarm_db();
    let (key, body) = renewal::tests::enrolled(db).await;
    db.install_renewal(&body, &key, Utc::now(), false)
        .await
        .unwrap();
    let lease = SecretString::new(body["lease"].as_str().unwrap());
    let psk = SecretString::new(body["epoch_psk"].as_str().unwrap());
    let current = SwarmStandingLease::decode(lease.expose_secret()).unwrap();
    let day = current.operational_epoch_day;
    let revision = current.operational_epoch_rev;
    for (hint, triggered) in [
        (None, false),
        (Some(format!("{day}.{revision}")), false),
        (Some(format!("{}.99", day + 1)), false),
        (Some(format!("{day}.+9")), false),
        (Some(format!("{day}.{}", revision + 1)), true),
    ] {
        let result = one_reply(
            &body,
            Some(&json!([])),
            hint.as_deref(),
            async {},
            async |coordinator| {
                let endpoints = SecretString::new(
                    json!({
                        "coordinator":coordinator,
                        "issuer":{"url":"https://127.0.0.1:1/profile", "token":"y".repeat(40),
                            "tls_root_der":"AQ=="}
                    })
                    .to_string(),
                );
                let mut stage = ProfileRenewalStage::Enrollment;
                let outcome = db
                    .fetch_profile_successor_observed(
                        &endpoints,
                        &key,
                        &SecretString::new("fixture"),
                        (&lease, Some(&psk)),
                        false,
                        (
                            || panic!("a hint cannot withdraw a current profile"),
                            &mut stage,
                        ),
                    )
                    .await;
                if triggered {
                    assert_eq!(stage, ProfileRenewalStage::QuorumRequest);
                }
                outcome
            },
        )
        .await;
        if triggered {
            assert!(
                result.is_err(),
                "the /renew listener was deliberately closed"
            );
        } else {
            assert!(matches!(result, Ok(None)));
        }
        let request = db.renewal_request(&key).await.unwrap().unwrap();
        assert_eq!(
            request["payload"]["previous_lease_id"],
            current.lease_id.to_string()
        );
    }
}

#[test]
fn embedded_wake_tracks_signed_midpoint_retry_and_utc_rollover() {
    let t = |s| DateTime::from_timestamp(s, 0).unwrap();
    let lease = Some((t(100), t(143)));
    assert_eq!(membership_wake(t(106), lease), t(121));
    assert_eq!(membership_wake(t(121), lease), t(132));
    assert_eq!(membership_wake(t(142), lease), t(143));
    assert_eq!(membership_wake(t(144), lease), t(174));
    assert_eq!(membership_wake(t(100), None), t(130));
    assert_eq!(
        membership_wake(t(86390), Some((t(86380), t(86500)))),
        t(86400)
    );
    assert_eq!(membership_wake(t(86399), None), t(86400));
}
