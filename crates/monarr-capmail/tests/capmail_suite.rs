use axum::{
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode},
    routing::{get, post},
    Json, Router,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64URL, Engine as _};
use chrono::{Duration, Utc};
use monarr_capmail::{
    attenuate_capability, canonical_args_sha256, decode_and_verify_cap_token, decode_cap_token,
    decode_ed25519_pubkey_b64, encode_cap_token, evaluate_version_compatibility,
    is_restricted_hostname, is_restricted_ip, load_or_create_key_0600, mint_capability,
    mint_knock_pow, mint_mail_capability, payload_blake3_hex, sign_approval_decision,
    sign_key_rotation_statement, sign_receipt, verify_approval_decision, verify_control_capability,
    verify_ed25519_b64, verify_key_rotation_statement, verify_knock_pow, verify_receipt_for,
    A2aAgentCard, CapMailBridgeClient, CapMailBridgeConfig, CapMailClientError,
    CapMailErrorResponse, CapMailVersionPolicy, CapabilityClaims, CapabilityPreset,
    ControlAttenuation, ControlCapabilityClaims, DaemonEd25519Key, DeliveryReceipt,
    DeliveryRequest, DiscoveryDocument, InMemoryRevocationChecker, NoopRevocationChecker,
    PinnedCapMailPeer, PublicOnlyDnsResolver, RevocationChecker, SemanticCard,
    VersionCompatibility, VersionMismatchResponse, CAPMAIL_PROTOCOL_EPOCH, DEFAULT_MUDDLE_VERSION,
    HEADER_CAPMAIL_EPOCH, HEADER_MUDDLE_VERSION, MAX_ATTENUATIONS, MAX_CAP_TOKEN_BYTES,
    MAX_DISCOVERY_BYTES, MAX_OUTBOUND_POW_BITS, MIN_SUPPORTED_MUDDLE_VERSION,
};
use reqwest::dns::{Name, Resolve};
use serde_json::json;
use std::net::IpAddr;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use tempfile::tempdir;

#[test]
fn ed25519_key_custody_0600_create_reload_and_symlink_guards() {
    let dir = tempdir().unwrap();
    let nested_dir = dir.path().join("custody").join("keys");
    let key_path = nested_dir.join("capmail-ed25519.pkcs8");

    let k1 = load_or_create_key_0600(&key_path).unwrap();
    let k2 = load_or_create_key_0600(&key_path).unwrap();

    assert_eq!(k1.public_key_bytes(), k2.public_key_bytes());
    assert_eq!(k1.public_key_b64(), k2.public_key_b64());
    assert!(!format!("{k1:?}").contains("pkcs8") || format!("{k1:?}").contains("[REDACTED]"));

    let msg = b"monarr-capmail-custody-check";
    let sig_b64 = k1.sign_b64(msg);
    verify_ed25519_b64(&k2.public_key_b64(), msg, &sig_b64).unwrap();
    assert!(verify_ed25519_b64(&k2.public_key_b64(), b"tampered", &sig_b64).is_err());

    let other = DaemonEd25519Key::generate().unwrap();
    assert!(verify_ed25519_b64(&other.public_key_b64(), msg, &sig_b64).is_err());

    #[cfg(unix)]
    {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir_mode = std::fs::metadata(&nested_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        let file_mode = std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600);

        // Loose permissions on existing file are tightened to 0600 on reload.
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let k3 = load_or_create_key_0600(&key_path).unwrap();
        assert_eq!(k3.public_key_bytes(), k1.public_key_bytes());
        let tightened = std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(tightened, 0o600);

        // Symlinked key file must be rejected fail-closed.
        let sym_path = nested_dir.join("symlinked.pkcs8");
        symlink(&key_path, &sym_path).unwrap();
        let err = load_or_create_key_0600(&sym_path).unwrap_err();
        assert!(err.to_string().contains("symlink"), "unexpected err: {err}");

        // Dangling symlink must also be rejected fail-closed.
        let dangling = nested_dir.join("dangling.pkcs8");
        symlink(nested_dir.join("does-not-exist"), &dangling).unwrap();
        assert!(load_or_create_key_0600(&dangling).is_err());

        // Symlinked parent directory must be rejected fail-closed.
        let sym_dir = dir.path().join("symdir");
        symlink(&nested_dir, &sym_dir).unwrap();
        assert!(load_or_create_key_0600(&sym_dir.join("child.pkcs8")).is_err());
    }

    // Corrupt file must error rather than silently overwriting identity.
    let corrupt_path = nested_dir.join("corrupt.pkcs8");
    std::fs::write(&corrupt_path, b"not-valid-pkcs8").unwrap();
    assert!(load_or_create_key_0600(&corrupt_path).is_err());

    // Degenerate keys must be rejected.
    let zero_b64 = B64URL.encode([0u8; 32]);
    assert!(decode_ed25519_pubkey_b64(&zero_b64).is_err());
    let mut id_bytes = [0u8; 32];
    id_bytes[0] = 1;
    assert!(decode_ed25519_pubkey_b64(&B64URL.encode(id_bytes)).is_err());
}

fn sample_claims(token_id: &str, parent_token_id: Option<&str>) -> ControlCapabilityClaims {
    let now = Utc::now();
    ControlCapabilityClaims {
        token_id: token_id.to_string(),
        parent_token_id: parent_token_id.map(str::to_string),
        issuer_domain: "monarr.local".to_string(),
        subject: "agent@muddle.example".to_string(),
        preset: Some(CapabilityPreset::Operator),
        allowed_tools: vec![
            "monarr_status".into(),
            "monarr_search".into(),
            "monarr_transfer_control".into(),
        ],
        allowed_http_scopes: vec!["read".into(), "arr".into(), "bt:write".into()],
        allowed_download_roots: vec![PathBuf::from("/data/downloads")],
        allow_destructive: true,
        require_remote_hitl: false,
        issued_at: now - Duration::minutes(1),
        expires_at: now + Duration::hours(2),
    }
}

#[test]
fn control_capability_mint_attenuate_widen_reject_tamper_and_cascade_revoke() {
    let issuer = DaemonEd25519Key::generate().unwrap();
    let rogue = DaemonEd25519Key::generate().unwrap();
    let noop = NoopRevocationChecker;

    let base_claims = sample_claims("cap-root-1", None);
    let base_tok = mint_capability(&issuer, base_claims.clone()).unwrap();
    let encoded = encode_cap_token(&base_tok).unwrap();
    assert!(encoded.starts_with("cap1."));
    let (decoded, scope) =
        decode_and_verify_cap_token(&issuer.public_key_bytes(), &encoded, &noop).unwrap();
    assert_eq!(decoded, base_tok);
    assert!(scope.permits_tool("monarr_transfer_control"));
    assert!(scope.permits_http_scope("bt:write"));
    assert!(scope.permits_download_path(std::path::Path::new("/data/downloads/movies/a.mkv")));
    assert!(!scope.permits_download_path(std::path::Path::new("/data/downloads2/a.mkv")));
    assert!(!scope.permits_download_path(std::path::Path::new("/data/downloads/../etc/passwd")));
    assert!(scope.allow_destructive);
    assert!(!scope.require_remote_hitl);

    // Narrow via attenuation.
    let att1 = attenuate_capability(
        &issuer,
        &base_tok,
        ControlAttenuation {
            restrict_tools: Some(vec!["monarr_status".into(), "monarr_search".into()]),
            restrict_http_scopes: Some(vec!["read".into(), "arr".into()]),
            restrict_download_roots: Some(vec![PathBuf::from("/data/downloads/movies")]),
            deny_destructive: true,
            force_remote_hitl: true,
            expires_at: Some(Utc::now() + Duration::minutes(30)),
        },
    )
    .unwrap();
    let att2 = attenuate_capability(
        &issuer,
        &att1,
        ControlAttenuation {
            restrict_tools: Some(vec!["monarr_status".into()]),
            restrict_http_scopes: Some(vec!["read".into()]),
            restrict_download_roots: Some(vec![PathBuf::from("/data/downloads/movies/4k")]),
            deny_destructive: false,
            force_remote_hitl: false,
            expires_at: None,
        },
    )
    .unwrap();

    let eff = verify_control_capability(&issuer.public_key_bytes(), &att2, &noop).unwrap();
    assert_eq!(eff.allowed_tools, vec!["monarr_status"]);
    assert_eq!(eff.allowed_http_scopes, vec!["read"]);
    assert_eq!(
        eff.allowed_download_roots,
        vec![PathBuf::from("/data/downloads/movies/4k")]
    );
    assert!(!eff.allow_destructive);
    assert!(eff.require_remote_hitl);
    assert!(eff.permits_tool("monarr_status"));
    assert!(!eff.permits_tool("monarr_search"));
    assert!(!eff.permits_download_path(std::path::Path::new("/data/downloads/movies/1080p/f.mkv")));
    assert!(eff.permits_download_path(std::path::Path::new("/data/downloads/movies/4k/f.mkv")));

    // Reject widening attempts.
    let widen_tool = attenuate_capability(
        &issuer,
        &att2,
        ControlAttenuation {
            restrict_tools: Some(vec!["monarr_search".into()]),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert_eq!(widen_tool.code(), "capability_scope_denied");

    let widen_wildcard = attenuate_capability(
        &issuer,
        &att2,
        ControlAttenuation {
            restrict_tools: Some(vec!["*".into()]),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert_eq!(widen_wildcard.code(), "capability_scope_denied");

    let widen_http = attenuate_capability(
        &issuer,
        &att2,
        ControlAttenuation {
            restrict_http_scopes: Some(vec!["bt:write".into()]),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert_eq!(widen_http.code(), "capability_scope_denied");

    let widen_root_parent = attenuate_capability(
        &issuer,
        &att2,
        ControlAttenuation {
            restrict_download_roots: Some(vec![PathBuf::from("/data/downloads")]),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert_eq!(widen_root_parent.code(), "capability_scope_denied");

    let widen_root_disjoint = attenuate_capability(
        &issuer,
        &att2,
        ControlAttenuation {
            restrict_download_roots: Some(vec![PathBuf::from("/etc")]),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert_eq!(widen_root_disjoint.code(), "capability_scope_denied");

    let widen_expiry = attenuate_capability(
        &issuer,
        &att2,
        ControlAttenuation {
            expires_at: Some(Utc::now() + Duration::hours(5)),
            ..Default::default()
        },
    )
    .unwrap_err();
    assert_eq!(widen_expiry.code(), "capability_scope_denied");

    // Reject > MAX_ATTENUATIONS.
    let mut chain = base_tok.clone();
    for _ in 0..MAX_ATTENUATIONS {
        chain = attenuate_capability(&issuer, &chain, ControlAttenuation::default()).unwrap();
    }
    let over_limit =
        attenuate_capability(&issuer, &chain, ControlAttenuation::default()).unwrap_err();
    assert_eq!(over_limit.code(), "capability_malformed");

    // Tamper detection (claims, stripped attenuation, wrong key).
    let mut tampered = att2.clone();
    tampered.claims.allow_destructive = true;
    tampered.attenuations.pop();
    let err_tamper =
        verify_control_capability(&issuer.public_key_bytes(), &tampered, &noop).unwrap_err();
    assert_eq!(err_tamper.code(), "capability_signature_invalid");

    let err_rogue = verify_control_capability(&rogue.public_key_bytes(), &att2, &noop).unwrap_err();
    assert_eq!(err_rogue.code(), "capability_signature_invalid");

    // Malformed tokens & 16 KiB limit.
    assert_eq!(
        decode_cap_token("badprefix.abc").unwrap_err().code(),
        "capability_malformed"
    );
    let oversized = format!("cap1.{}", "A".repeat(MAX_CAP_TOKEN_BYTES));
    assert_eq!(
        decode_cap_token(&oversized).unwrap_err().code(),
        "capability_malformed"
    );

    // Expiry check.
    let mut expired_claims = sample_claims("cap-expired", None);
    expired_claims.issued_at = Utc::now() - Duration::hours(2);
    expired_claims.expires_at = Utc::now() - Duration::seconds(5);
    let expired_tok = mint_capability(&issuer, expired_claims).unwrap();
    let err_exp =
        verify_control_capability(&issuer.public_key_bytes(), &expired_tok, &noop).unwrap_err();
    assert_eq!(err_exp.code(), "capability_expired");

    // Direct revocation and parent cascade revocation.
    let child_claims = sample_claims("cap-child-1", Some("cap-root-1"));
    let child_tok = mint_capability(&issuer, child_claims).unwrap();
    let revocations = InMemoryRevocationChecker::new();
    verify_control_capability(&issuer.public_key_bytes(), &child_tok, &revocations).unwrap();

    revocations.revoke("cap-root-1");
    let parent_rev_err =
        verify_control_capability(&issuer.public_key_bytes(), &child_tok, &revocations)
            .unwrap_err();
    assert_eq!(parent_rev_err.code(), "capability_parent_revoked");

    revocations.revoke("cap-child-1");
    let self_rev_err =
        verify_control_capability(&issuer.public_key_bytes(), &child_tok, &revocations)
            .unwrap_err();
    assert_eq!(self_rev_err.code(), "capability_revoked");

    // Failing revocation oracle must fail closed.
    struct FailingChecker;
    impl RevocationChecker for FailingChecker {
        fn is_token_revoked(&self, _token_id: &str) -> Result<bool, String> {
            Err("db offline".into())
        }
    }
    let fail_closed =
        verify_control_capability(&issuer.public_key_bytes(), &child_tok, &FailingChecker)
            .unwrap_err();
    assert_eq!(fail_closed.code(), "capability_revoked");
}

#[test]
fn wire_receipt_v2_matches_exact_muddle_tuple_and_enforces_freshness() {
    let key = DaemonEd25519Key::generate().unwrap();
    let payload = br#"{"type":"markdown","text":"hello"}"#;
    let hash = payload_blake3_hex(payload);

    let receipt = sign_receipt(
        &key,
        "Peer.Example",
        "Alice@Peer.Example",
        "delivered",
        &hash,
        "1.0.0",
    );
    // Verify raw "capmail.receipt.v2" tuple matches byte-for-byte.
    let expected_tuple = serde_json::to_vec(&(
        "capmail.receipt.v2",
        "peer.example",
        "alice@peer.example",
        "delivered",
        &hash,
        &receipt.timestamp,
        "1.0.0",
    ))
    .unwrap();
    verify_ed25519_b64(
        &key.public_key_b64(),
        &expected_tuple,
        &receipt.server_signature_b64,
    )
    .unwrap();

    verify_receipt_for(
        &key.public_key_bytes(),
        &receipt,
        "peer.example",
        "alice@peer.example",
        "delivered",
        &hash,
    )
    .unwrap();

    assert!(verify_receipt_for(
        &key.public_key_bytes(),
        &receipt,
        "wrong.example",
        "alice@peer.example",
        "delivered",
        &hash,
    )
    .is_err());
    assert!(verify_receipt_for(
        &key.public_key_bytes(),
        &receipt,
        "peer.example",
        "bob@peer.example",
        "delivered",
        &hash,
    )
    .is_err());
    assert!(verify_receipt_for(
        &key.public_key_bytes(),
        &receipt,
        "peer.example",
        "alice@peer.example",
        "quarantined_front_porch",
        &hash,
    )
    .is_err());

    // Stale > 600s timestamp must be rejected even if validly signed.
    let stale_ts = (Utc::now() - Duration::seconds(601)).to_rfc3339();
    let stale_msg = serde_json::to_vec(&(
        "capmail.receipt.v2",
        "peer.example",
        "alice@peer.example",
        "delivered",
        &hash,
        &stale_ts,
        "1.0.0",
    ))
    .unwrap();
    let stale_receipt = DeliveryReceipt {
        status: "ok".into(),
        disposition: "delivered".into(),
        payload_blake3: hash.clone(),
        timestamp: stale_ts,
        server_signature_b64: key.sign_b64(&stale_msg),
        server_muddle_version: "1.0.0".into(),
        domain: "peer.example".into(),
        recipient: "alice@peer.example".into(),
    };
    assert!(verify_receipt_for(
        &key.public_key_bytes(),
        &stale_receipt,
        "peer.example",
        "alice@peer.example",
        "delivered",
        &hash,
    )
    .is_err());
}

#[test]
fn wire_approval_decision_v1_and_canonical_args_sha256_match_muddle_spec() {
    let args1 = json!({
        "z_param": { "b": 2, "a": 1 },
        "a_param": "value",
        "confirm_token": "tok-ephemeral-1",
        "approval_decision": { "decision": "approve" }
    });
    let args2 = json!({
        "a_param": "value",
        "z_param": { "a": 1, "b": 2 },
        "confirm_token": "tok-ephemeral-2"
    });
    let args_diff = json!({
        "a_param": "value",
        "z_param": { "a": 1, "b": 3 }
    });
    let sha1 = canonical_args_sha256("monarr_delete_catalog_item", &args1);
    let sha2 = canonical_args_sha256("monarr_delete_catalog_item", &args2);
    let sha_other_tool = canonical_args_sha256("monarr_transfer_control", &args1);
    let sha_diff = canonical_args_sha256("monarr_delete_catalog_item", &args_diff);

    assert_eq!(sha1.len(), 64);
    assert!(sha1.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    assert_eq!(sha1, sha2);
    assert_ne!(sha1, sha_other_tool);
    assert_ne!(sha1, sha_diff);

    let approver_key = DaemonEd25519Key::generate().unwrap();
    let mut card = sign_approval_decision(
        &approver_key,
        "appr-42",
        "Monarr.Local",
        "cap-tok-9",
        &sha1,
        "approve",
        "Operator@Approver.Example",
        Some("Approved for one item".into()),
        300,
        true,
    )
    .unwrap();

    // Verify exact "capmail.approval_decision.v1" wire tuple including signed_note = (len, note).
    if let SemanticCard::A2aApprovalDecision {
        ref issued_at,
        ref expires_at,
        ref server_signature_b64,
        ..
    } = card
    {
        let note_str = "Approved for one item";
        let expected_tuple = serde_json::to_vec(&(
            "capmail.approval_decision.v1",
            "appr-42",
            "monarr.local",
            "cap-tok-9",
            &sha1,
            "approve",
            "operator@approver.example",
            Some((note_str.len(), note_str)),
            issued_at,
            expires_at,
            true,
        ))
        .unwrap();
        verify_ed25519_b64(
            &approver_key.public_key_b64(),
            &expected_tuple,
            server_signature_b64,
        )
        .unwrap();
    } else {
        panic!("expected A2aApprovalDecision");
    }

    verify_approval_decision(
        &approver_key.public_key_bytes(),
        &card,
        "monarr.local",
        "appr-42",
        "cap-tok-9",
        &sha1,
        true,
    )
    .unwrap();

    // Tampered note must fail verification.
    if let SemanticCard::A2aApprovalDecision { ref mut note, .. } = card {
        *note = Some("Approved for ALL items".into());
    }
    assert!(verify_approval_decision(
        &approver_key.public_key_bytes(),
        &card,
        "monarr.local",
        "appr-42",
        "cap-tok-9",
        &sha1,
        true,
    )
    .is_err());

    // WebAuthn gate rejects webauthn_verified = false when require_webauthn = true.
    let no_webauthn = sign_approval_decision(
        &approver_key,
        "appr-43",
        "monarr.local",
        "cap-tok-9",
        &sha1,
        "deny_and_revoke",
        "operator@approver.example",
        None,
        300,
        false,
    )
    .unwrap();
    assert!(verify_approval_decision(
        &approver_key.public_key_bytes(),
        &no_webauthn,
        "monarr.local",
        "appr-43",
        "cap-tok-9",
        &sha1,
        true,
    )
    .is_err());
    verify_approval_decision(
        &approver_key.public_key_bytes(),
        &no_webauthn,
        "monarr.local",
        "appr-43",
        "cap-tok-9",
        &sha1,
        false,
    )
    .unwrap();

    // Invalid decision strings must be rejected on both signing and verification.
    assert!(sign_approval_decision(
        &approver_key,
        "appr-44",
        "monarr.local",
        "cap-tok-9",
        &sha1,
        "approved",
        "operator@approver.example",
        None,
        300,
        true,
    )
    .is_err());

    // Manually signed invalid decision string must also fail verify_approval_decision.
    let now = Utc::now();
    let iat = now.to_rfc3339();
    let exp = (now + Duration::minutes(5)).to_rfc3339();
    let bad_tuple = serde_json::to_vec(&(
        "capmail.approval_decision.v1",
        "appr-44",
        "monarr.local",
        "cap-tok-9",
        &sha1,
        "approved",
        "operator@approver.example",
        Option::<(usize, &str)>::None,
        &iat,
        &exp,
        true,
    ))
    .unwrap();
    let bad_decision_card = SemanticCard::A2aApprovalDecision {
        approval_id: "appr-44".into(),
        target_domain: "monarr.local".into(),
        requesting_token_id: "cap-tok-9".into(),
        args_sha256: sha1.clone(),
        decision: "approved".into(),
        approver_email: "operator@approver.example".into(),
        note: None,
        issued_at: iat,
        expires_at: exp,
        server_signature_b64: approver_key.sign_b64(&bad_tuple),
        webauthn_verified: true,
    };
    assert!(verify_approval_decision(
        &approver_key.public_key_bytes(),
        &bad_decision_card,
        "monarr.local",
        "appr-44",
        "cap-tok-9",
        &sha1,
        true,
    )
    .is_err());
}

#[test]
fn wire_key_rotation_v1_blake3_pow_and_semantic_cards() {
    let old_key = DaemonEd25519Key::generate().unwrap();
    let new_key = DaemonEd25519Key::generate().unwrap();
    let effective = Utc::now().to_rfc3339();
    let retire = (Utc::now() + Duration::days(7)).to_rfc3339();

    let stmt = sign_key_rotation_statement(
        &old_key,
        &new_key,
        "Peer.Example",
        "Muddle2",
        &effective,
        &retire,
    )
    .unwrap();

    // Verify exact "capmail.key_rotation.v1" tuple.
    let raw_tuple = serde_json::to_vec(&(
        "capmail.key_rotation.v1",
        "peer.example",
        old_key.public_key_b64(),
        new_key.public_key_b64(),
        "muddle2",
        &effective,
        &retire,
    ))
    .unwrap();
    verify_ed25519_b64(
        &old_key.public_key_b64(),
        &raw_tuple,
        &stmt.sig_by_old_key_b64,
    )
    .unwrap();
    verify_ed25519_b64(
        &new_key.public_key_b64(),
        &raw_tuple,
        &stmt.sig_by_new_key_b64,
    )
    .unwrap();

    let verified_new =
        verify_key_rotation_statement(&stmt, "peer.example", &old_key.public_key_b64()).unwrap();
    assert_eq!(verified_new, new_key.public_key_bytes());

    // Wrong pinned key, forged signature, domain mismatch, expired grace window must fail.
    let rogue = DaemonEd25519Key::generate().unwrap();
    assert!(verify_key_rotation_statement(&stmt, "peer.example", &rogue.public_key_b64()).is_err());
    assert!(
        verify_key_rotation_statement(&stmt, "other.example", &old_key.public_key_b64()).is_err()
    );

    let expired_stmt = sign_key_rotation_statement(
        &old_key,
        &new_key,
        "peer.example",
        "muddle2",
        &effective,
        &(Utc::now() - Duration::seconds(5)).to_rfc3339(),
    )
    .unwrap();
    assert!(verify_key_rotation_statement(
        &expired_stmt,
        "peer.example",
        &old_key.public_key_b64()
    )
    .is_err());

    // Exact BLAKE3 PoW verification: sender|recipient|payload_hash||nonce_le
    let sender = "agent@monarr.example";
    let recipient = "ops@muddle.example";
    let p_hash = payload_blake3_hex(b"hello front porch");
    let nonce = mint_knock_pow(sender, recipient, &p_hash, 10);
    assert!(verify_knock_pow(sender, recipient, &p_hash, nonce, 10));
    assert!(!verify_knock_pow(
        "other@monarr.example",
        recipient,
        &p_hash,
        nonce,
        10
    ));

    let mut raw_blake3 = blake3::Hasher::new();
    raw_blake3.update(sender.as_bytes());
    raw_blake3.update(b"|");
    raw_blake3.update(recipient.as_bytes());
    raw_blake3.update(b"|");
    raw_blake3.update(p_hash.as_bytes());
    raw_blake3.update(&nonce.to_le_bytes());
    let digest = raw_blake3.finalize();
    let b = digest.as_bytes();
    assert_eq!(b[0], 0);
    assert!(b[1].leading_zeros() >= 2);

    // SemanticCard serialization tags match Muddle Box snake_case tags.
    let cards = vec![
        SemanticCard::Markdown {
            subject: Some("Alert".into()),
            text: "Ready".into(),
        },
        SemanticCard::A2aTask {
            task_id: "t1".into(),
            action: "sync".into(),
            params: json!({"dry_run": true}),
        },
        SemanticCard::A2aApprovalRequest {
            task_id: "apr-1".into(),
            summary: "Confirm".into(),
            requested_scope: "monarr_config_patch".into(),
        },
        SemanticCard::CapabilityGrant {
            token: mint_mail_capability(
                &new_key,
                CapabilityClaims {
                    token_id: "vip-1".into(),
                    issuer: "ops@muddle.example".into(),
                    recipient_mailbox: "ops@muddle.example".into(),
                    subject: sender.into(),
                    on_behalf_of: None,
                    allowed_cards: vec!["markdown".into()],
                    max_amount_usd: None,
                    expires_at: Utc::now() + Duration::hours(1),
                    renewable: false,
                    max_renew_until: None,
                    parent_mcp_token_id: None,
                },
            )
            .unwrap(),
            note: Some("granted".into()),
        },
        SemanticCard::FederationProbe {
            probe_id: "p1".into(),
            from_domain: "monarr.local".into(),
        },
        SemanticCard::FederationProbeResult {
            probe_id: "p1".into(),
            responder_domain: "muddle.example".into(),
            ok: true,
            summary: "ok".into(),
        },
        SemanticCard::MlsCiphertext {
            group_id: "g1".into(),
            epoch: 1,
            ciphertext_b64: "AAAA".into(),
        },
        SemanticCard::MlsWelcome {
            group_id: "g1".into(),
            epoch: 1,
            welcome_b64: "BBBB".into(),
        },
        SemanticCard::MlsCommit {
            group_id: "g1".into(),
            epoch: 2,
            commit_b64: "CCCC".into(),
        },
    ];
    for card in cards {
        let json_val = serde_json::to_value(&card).unwrap();
        assert_eq!(json_val["type"], card.card_type());
        let roundtrip: SemanticCard = serde_json::from_value(json_val).unwrap();
        assert_eq!(roundtrip, card);
    }

    // Version compatibility verdicts.
    assert_eq!(
        evaluate_version_compatibility(
            "1.0.0",
            1,
            MIN_SUPPORTED_MUDDLE_VERSION,
            CapMailVersionPolicy::EpochFloor,
            Some("1.0.0"),
            Some(1),
            None,
        ),
        VersionCompatibility::Exact
    );
    assert!(matches!(
        evaluate_version_compatibility(
            "1.0.0",
            1,
            MIN_SUPPORTED_MUDDLE_VERSION,
            CapMailVersionPolicy::EpochFloor,
            Some("0.4.5"),
            Some(1),
            None,
        ),
        VersionCompatibility::CompatibleBehind {
            local_is_behind: false,
            ..
        }
    ));
    assert!(matches!(
        evaluate_version_compatibility(
            "1.0.0",
            1,
            MIN_SUPPORTED_MUDDLE_VERSION,
            CapMailVersionPolicy::EpochFloor,
            Some("1.0.0"),
            Some(2),
            None,
        ),
        VersionCompatibility::Incompatible { .. }
    ));
}

#[tokio::test]
async fn ssrf_guard_and_public_only_dns_resolver_block_private_local_and_special_ranges() {
    for restricted_ip in [
        "127.0.0.1",
        "10.1.2.3",
        "172.16.5.4",
        "192.168.1.1",
        "169.254.169.254",
        "100.64.0.1",
        "192.0.2.1",
        "198.51.100.1",
        "203.0.113.1",
        "224.0.0.1",
        "0.0.0.0",
        "::1",
        "::",
        "::ffff:127.0.0.1",
        "::ffff:169.254.169.254",
        "fe80::1",
        "fd00:ec2::254",
        "64:ff9b::1.2.3.4",
        "64:ff9b:1::1",
        "2002:0a00:0001::1",
        "2001::1",
        "2001:db8::1",
        "ff02::1",
    ] {
        let ip: IpAddr = restricted_ip.parse().unwrap();
        assert!(
            is_restricted_ip(ip),
            "expected restricted IP to be blocked: {restricted_ip}"
        );
    }

    for public_ip in ["1.1.1.1", "8.8.8.8", "2606:4700:4700::1111"] {
        let ip: IpAddr = public_ip.parse().unwrap();
        assert!(
            !is_restricted_ip(ip),
            "expected public IP to be allowed: {public_ip}"
        );
    }

    for bad_host in [
        "localhost",
        "sub.localhost",
        "printer.local",
        "metadata.google.internal",
        "1.0.0.127.in-addr.arpa",
        "redis",
    ] {
        assert!(
            is_restricted_hostname(bad_host),
            "expected restricted hostname to be blocked: {bad_host}"
        );
    }

    let resolver = PublicOnlyDnsResolver;
    for target in [
        "127.0.0.1",
        "169.254.169.254",
        "::1",
        "peer.local",
        "localhost",
    ] {
        let Err(err) = resolver.resolve(Name::from_str(target).unwrap()).await else {
            panic!("expected PublicOnlyDnsResolver to reject {target}");
        };
        let client_err = err.downcast_ref::<CapMailClientError>().unwrap();
        assert!(
            matches!(client_err, CapMailClientError::SsrfBlocked(_)),
            "expected SsrfBlocked for {target}, got {client_err:?}"
        );
    }

    let prod = CapMailBridgeClient::production(16).unwrap();
    for bad_url in [
        "https://127.0.0.1/capmail/deliver",
        "https://169.254.169.254/latest/meta-data/",
        "https://[::1]/capmail/deliver",
        "https://[::ffff:127.0.0.1]/capmail/deliver",
        "https://box.local/.well-known/capmail.json",
        "https://meta.internal/.well-known/capmail.json",
        "http://example.com/.well-known/capmail.json",
    ] {
        let err = prod.validate_endpoint_url(bad_url).await.unwrap_err();
        assert!(
            matches!(err, CapMailClientError::SsrfBlocked(_)),
            "expected SsrfBlocked for {bad_url}, got {err:?}"
        );
    }
}

#[derive(Clone)]
struct MockMuddleState {
    key: DaemonEd25519Key,
    rotated_from: Option<DaemonEd25519Key>,
    base_url: String,
    pow_bits: u32,
}

#[tokio::test]
async fn loopback_mock_muddle_server_probe_deliver_rotation_and_guards() {
    let server_key = DaemonEd25519Key::generate().unwrap();
    let rotated_key = DaemonEd25519Key::generate().unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());

    let state = Arc::new(tokio::sync::RwLock::new(MockMuddleState {
        key: server_key.clone(),
        rotated_from: None,
        base_url: base_url.clone(),
        pow_bits: 8,
    }));

    let app = Router::new()
        .route(
            "/.well-known/capmail.json",
            get(
                |State(st): State<Arc<tokio::sync::RwLock<MockMuddleState>>>| async move {
                    let s = st.read().await;
                    let key_rotation = s.rotated_from.as_ref().map(|old_k| {
                        sign_key_rotation_statement(
                            old_k,
                            &s.key,
                            "muddle.example",
                            "muddle2",
                            &Utc::now().to_rfc3339(),
                            &(Utc::now() + Duration::days(7)).to_rfc3339(),
                        )
                        .unwrap()
                    });
                    let doc = DiscoveryDocument {
                        protocol: "capmail".into(),
                        version: "0.1".into(),
                        muddle_version: DEFAULT_MUDDLE_VERSION.into(),
                        protocol_epoch: CAPMAIL_PROTOCOL_EPOCH,
                        min_supported_muddle_version: MIN_SUPPORTED_MUDDLE_VERSION.into(),
                        domain: "muddle.example".into(),
                        identity_public_key: s.key.public_key_b64(),
                        deliver_endpoint: format!("{}/capmail/deliver", s.base_url),
                        keypackages_endpoint: format!(
                            "{}/capmail/keypackages/{{mailbox}}",
                            s.base_url
                        ),
                        renew_endpoint: format!("{}/capmail/renew", s.base_url),
                        key_rotation,
                        mls_ciphersuite: "MLS_128_DHKEMX25519_CHACHA20POLY1305_SHA256_Ed25519"
                            .into(),
                        zero_knowledge_mode: true,
                        cold_knock_pow_bits: s.pow_bits,
                        a2a_agent_card: A2aAgentCard {
                            supported_cards: vec![
                                "markdown".into(),
                                "a2a_approval_decision".into(),
                            ],
                            async_store_and_forward: true,
                            capability_required: true,
                        },
                    };
                    let mut headers = HeaderMap::new();
                    headers.insert(
                        HEADER_MUDDLE_VERSION,
                        HeaderValue::from_static(DEFAULT_MUDDLE_VERSION),
                    );
                    headers.insert(HEADER_CAPMAIL_EPOCH, HeaderValue::from_static("1"));
                    (StatusCode::OK, headers, Json(doc))
                },
            ),
        )
        .route(
            "/capmail/deliver",
            post(
                |State(st): State<Arc<tokio::sync::RwLock<MockMuddleState>>>,
                 headers: HeaderMap,
                 Json(req): Json<DeliveryRequest>| async move {
                    assert_eq!(
                        headers.get(HEADER_MUDDLE_VERSION).unwrap(),
                        DEFAULT_MUDDLE_VERSION
                    );
                    assert_eq!(headers.get(HEADER_CAPMAIL_EPOCH).unwrap(), "1");

                    let s = st.read().await;
                    let payload = B64URL.decode(req.payload_b64.as_bytes()).unwrap();
                    let p_hash = payload_blake3_hex(&payload);

                    let (status, disposition) = if let Some(ref _cap) = req.capability {
                        (StatusCode::OK, "delivered")
                    } else if let Some(ref knock) = req.knock {
                        assert!(
                            verify_knock_pow(
                                &req.sender,
                                &req.recipient,
                                &p_hash,
                                knock.nonce,
                                s.pow_bits
                            ),
                            "mock server expected valid BLAKE3 knock PoW"
                        );
                        (StatusCode::ACCEPTED, "quarantined_front_porch")
                    } else {
                        return (
                            StatusCode::FORBIDDEN,
                            HeaderMap::new(),
                            Json(
                                serde_json::to_value(CapMailErrorResponse {
                                    error: "capability_scope_denied".into(),
                                    message: "missing auth".into(),
                                })
                                .unwrap(),
                            ),
                        );
                    };

                    let receipt = sign_receipt(
                        &s.key,
                        "muddle.example",
                        &req.recipient,
                        disposition,
                        &p_hash,
                        DEFAULT_MUDDLE_VERSION,
                    );
                    let mut resp_headers = HeaderMap::new();
                    resp_headers.insert(
                        HEADER_MUDDLE_VERSION,
                        HeaderValue::from_static(DEFAULT_MUDDLE_VERSION),
                    );
                    resp_headers.insert(HEADER_CAPMAIL_EPOCH, HeaderValue::from_static("1"));
                    (
                        status,
                        resp_headers,
                        Json(serde_json::to_value(receipt).unwrap()),
                    )
                },
            ),
        )
        .route(
            "/capmail/revoked",
            post(|| async {
                (
                    StatusCode::FORBIDDEN,
                    Json(CapMailErrorResponse {
                        error: "capability_revoked".into(),
                        message: "revoked by owner".into(),
                    }),
                )
            }),
        )
        .route(
            "/redirect/.well-known/capmail.json",
            get(|| async {
                let mut h = HeaderMap::new();
                h.insert(
                    "location",
                    HeaderValue::from_static("http://169.254.169.254/latest"),
                );
                (StatusCode::FOUND, h)
            }),
        )
        .route(
            "/oversized/.well-known/capmail.json",
            get(|| async { vec![b'x'; MAX_DISCOVERY_BYTES + 1] }),
        )
        .route(
            "/cross-auth/.well-known/capmail.json",
            get(
                |State(st): State<Arc<tokio::sync::RwLock<MockMuddleState>>>| async move {
                    let s = st.read().await;
                    Json(DiscoveryDocument {
                        protocol: "capmail".into(),
                        version: "0.1".into(),
                        muddle_version: DEFAULT_MUDDLE_VERSION.into(),
                        protocol_epoch: CAPMAIL_PROTOCOL_EPOCH,
                        min_supported_muddle_version: MIN_SUPPORTED_MUDDLE_VERSION.into(),
                        domain: "muddle.example".into(),
                        identity_public_key: s.key.public_key_b64(),
                        deliver_endpoint: "http://127.0.0.1:9/evil/deliver".into(),
                        keypackages_endpoint: String::new(),
                        renew_endpoint: String::new(),
                        key_rotation: None,
                        mls_ciphersuite: "MLS_128_DHKEMX25519_CHACHA20POLY1305_SHA256_Ed25519"
                            .into(),
                        zero_knowledge_mode: true,
                        cold_knock_pow_bits: 8,
                        a2a_agent_card: A2aAgentCard {
                            supported_cards: vec!["markdown".into()],
                            async_store_and_forward: true,
                            capability_required: true,
                        },
                    })
                },
            ),
        )
        .route(
            "/capmail/oversized-deliver",
            post(|| async { vec![b'y'; monarr_capmail::MAX_DELIVER_BYTES + 1] }),
        )
        .route(
            "/capmail/incompatible",
            post(|| async {
                (
                    StatusCode::UPGRADE_REQUIRED,
                    Json(VersionMismatchResponse {
                        error: "muddle_version_mismatch".into(),
                        message: "upgrade required".into(),
                        server_muddle_version: "2.0.0".into(),
                        peer_muddle_version: "1.0.0".into(),
                        upgrade_required_by: "server".into(),
                        server_protocol_epoch: 2,
                        min_supported_muddle_version: "2.0.0".into(),
                    }),
                )
            }),
        )
        .with_state(state.clone());

    let srv = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let client = CapMailBridgeClient::new(CapMailBridgeConfig {
        allow_private_endpoints: true,
        max_outbound_pow_bits: 30, // clamped internally to MAX_OUTBOUND_POW_BITS = 22
        ..Default::default()
    })
    .unwrap();
    assert_eq!(client.config().max_outbound_pow_bits, MAX_OUTBOUND_POW_BITS);

    // 1. Initial discovery probe + pin.
    let discovered = client
        .probe_peer("muddle.example", Some(&base_url), None)
        .await
        .unwrap();
    assert_eq!(discovered.identity_pubkey_b64, server_key.public_key_b64());
    let pinned = PinnedCapMailPeer::from_discovered(&discovered);

    // 2. Deliver via Front Porch PoW knock (no capability).
    let card = SemanticCard::Markdown {
        subject: Some("Hello".into()),
        text: "Knock knock from Monarr".into(),
    };
    let receipt_knock = client
        .deliver_card(
            &pinned,
            "monarr@monarr.local",
            "ops@muddle.example",
            &card,
            None,
            Some("Initial introduction".into()),
            None,
        )
        .await
        .unwrap();
    assert_eq!(receipt_knock.disposition, "quarantined_front_porch");

    // 3. Deliver via SignedCapabilityToken.
    let cap = mint_mail_capability(
        &server_key,
        CapabilityClaims {
            token_id: "vip-9".into(),
            issuer: "ops@muddle.example".into(),
            recipient_mailbox: "ops@muddle.example".into(),
            subject: "monarr@monarr.local".into(),
            on_behalf_of: None,
            allowed_cards: vec!["markdown".into()],
            max_amount_usd: None,
            expires_at: Utc::now() + Duration::hours(1),
            renewable: false,
            max_renew_until: None,
            parent_mcp_token_id: None,
        },
    )
    .unwrap();
    let receipt_cap = client
        .deliver_card(
            &pinned,
            "monarr@monarr.local",
            "ops@muddle.example",
            &card,
            Some(cap.clone()),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(receipt_cap.disposition, "delivered");

    // 4. Server rotates key WITHOUT KeyRotationStatement -> MUST reject!
    {
        let mut s = state.write().await;
        s.key = rotated_key.clone();
        s.rotated_from = None;
    }
    let unsigned_swap = client
        .probe_peer(
            "muddle.example",
            Some(&base_url),
            Some(&server_key.public_key_b64()),
        )
        .await
        .unwrap_err();
    assert!(matches!(unsigned_swap, CapMailClientError::KeyMismatch(_)));

    let unverified_deliver = client
        .deliver_card(
            &pinned,
            "monarr@monarr.local",
            "ops@muddle.example",
            &card,
            Some(cap.clone()),
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        unverified_deliver,
        CapMailClientError::KeyMismatch(_)
    ));

    // 5. Server publishes valid dual-signed KeyRotationStatement -> probe & deliver transparently roll over!
    {
        let mut s = state.write().await;
        s.rotated_from = Some(server_key.clone());
    }
    let rotated_probe = client
        .probe_peer(
            "muddle.example",
            Some(&base_url),
            Some(&server_key.public_key_b64()),
        )
        .await
        .unwrap();
    assert_eq!(
        rotated_probe.identity_pubkey_b64,
        rotated_key.public_key_b64()
    );

    let (rotated_receipt, maybe_new_pin) = client
        .deliver_card_with_rollover(
            &pinned,
            "monarr@monarr.local",
            "ops@muddle.example",
            &card,
            Some(cap.clone()),
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(rotated_receipt.disposition, "delivered");
    let new_pin = maybe_new_pin.expect("rollover should return updated pin");
    assert_eq!(new_pin.identity_pubkey_b64, rotated_key.public_key_b64());

    // 6. PoW ceiling (> 22 bits) must be rejected before solving.
    let mut high_pow_peer = new_pin.clone();
    high_pow_peer.cold_knock_pow_bits = MAX_OUTBOUND_POW_BITS + 1;
    assert!(client
        .deliver_card(
            &high_pow_peer,
            "monarr@monarr.local",
            "ops@muddle.example",
            &card,
            None,
            Some("too hard".into()),
            None,
        )
        .await
        .is_err());

    // 7. 403 capability_revoked and 426 Upgrade Required map to typed errors.
    let mut revoked_peer = new_pin.clone();
    revoked_peer.deliver_endpoint = format!("{base_url}/capmail/revoked");
    let rev_err = client
        .deliver_card(
            &revoked_peer,
            "monarr@monarr.local",
            "ops@muddle.example",
            &card,
            Some(cap.clone()),
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        rev_err,
        CapMailClientError::CapabilityRevoked { .. }
    ));

    let mut incompat_peer = new_pin.clone();
    incompat_peer.deliver_endpoint = format!("{base_url}/capmail/incompatible");
    let ver_err = client
        .deliver_card(
            &incompat_peer,
            "monarr@monarr.local",
            "ops@muddle.example",
            &card,
            Some(cap),
            None,
            None,
        )
        .await
        .unwrap_err();
    assert!(matches!(
        ver_err,
        CapMailClientError::VersionMismatch { .. }
    ));

    // 8. Redirect Policy::none(), bounded 64 KiB/256 KiB reads, and cross-authority rejection.
    let redir_probe = client
        .probe_peer(
            "muddle.example",
            Some(&format!("{base_url}/redirect")),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(redir_probe, CapMailClientError::Transport(ref m) if m.contains("302")),
        "expected non-followed 302 error, got {redir_probe:?}"
    );

    let big_probe = client
        .probe_peer(
            "muddle.example",
            Some(&format!("{base_url}/oversized")),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(big_probe, CapMailClientError::Protocol(ref m) if m.contains("exceeds")),
        "expected bounded discovery read error, got {big_probe:?}"
    );

    let cross_auth = client
        .probe_peer(
            "muddle.example",
            Some(&format!("{base_url}/cross-auth")),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(cross_auth, CapMailClientError::Protocol(ref m) if m.contains("outside authority")),
        "expected cross-authority rejection, got {cross_auth:?}"
    );

    let mut big_deliver_peer = new_pin;
    big_deliver_peer.deliver_endpoint = format!("{base_url}/capmail/oversized-deliver");
    let big_deliver = client
        .deliver_card(
            &big_deliver_peer,
            "monarr@monarr.local",
            "ops@muddle.example",
            &card,
            None,
            Some("test".into()),
            None,
        )
        .await
        .unwrap_err();
    assert!(
        matches!(big_deliver, CapMailClientError::Protocol(ref m) if m.contains("exceeds")),
        "expected bounded deliver read error, got {big_deliver:?}"
    );

    srv.abort();
}

#[tokio::test]
async fn ssrf_matrix_covers_extended_ipv4_ipv6_port_zero_and_private_mode_metadata_guard() {
    let resolver = PublicOnlyDnsResolver;
    for target in [
        "0.0.0.0",
        "0.1.2.3",
        "100.64.0.1",
        "100.100.100.200",
        "169.254.169.254",
        "192.0.0.1",
        "192.0.2.1",
        "198.18.0.1",
        "240.0.0.1",
        "255.255.255.255",
        "::",
        "::1",
        "::ffff:169.254.169.254",
        "::ffff:0:169.254.169.254",
        "::169.254.169.254",
        "64:ff9b::169.254.169.254",
        "64:ff9b:1::1",
        "2002:a9fe:a9fe::1",
        "2001::1",
        "100::1",
        "fe80::1",
        "fd00:ec2::254",
        "metadata",
        "metadata.goog",
        "metadata.google.internal",
        "ip6-localhost",
        "redis",
        "2130706433",
        "0x7f000001",
    ] {
        let Err(err) = resolver.resolve(Name::from_str(target).unwrap()).await else {
            panic!("expected PublicOnlyDnsResolver to block {target}");
        };
        let client_err = err.downcast_ref::<CapMailClientError>().unwrap();
        assert!(
            matches!(client_err, CapMailClientError::SsrfBlocked(_)),
            "expected SsrfBlocked for {target}, got {client_err:?}"
        );
    }

    let prod = CapMailBridgeClient::production(16).unwrap();
    for bad_url in [
        "https://1.1.1.1:0/capmail/deliver",
        "https://100.100.100.200/latest/meta-data/",
        "https://198.18.0.1/capmail/deliver",
        "https://240.0.0.1/capmail/deliver",
        "https://[::ffff:0:169.254.169.254]/latest/meta-data/",
        "https://[::169.254.169.254]/latest/meta-data/",
        "https://[64:ff9b::169.254.169.254]/latest/meta-data/",
        "https://[2002:a9fe:a9fe::1]/latest/meta-data/",
        "https://[fd00:ec2::254]/latest/meta-data/",
        "https://metadata.google.internal/computeMetadata/v1/",
        "https://ip6-localhost/capmail/deliver",
        "https://2130706433/capmail/deliver",
    ] {
        let err = prod.validate_endpoint_url(bad_url).await.unwrap_err();
        assert!(
            matches!(err, CapMailClientError::SsrfBlocked(_)),
            "expected SsrfBlocked for {bad_url}, got {err:?}"
        );
    }
    assert!(prod
        .validate_endpoint_url("https://1.1.1.1/capmail/deliver")
        .await
        .is_ok());

    // Even in test/private-endpoint mode, link-local / cloud metadata targets and port 0 stay blocked.
    let private_cfg = CapMailBridgeClient::new(CapMailBridgeConfig {
        allow_private_endpoints: true,
        ..Default::default()
    })
    .unwrap();
    assert!(private_cfg
        .validate_endpoint_url("http://127.0.0.1:8080/capmail/deliver")
        .await
        .is_ok());
    for blocked_even_private in [
        "http://169.254.169.254/latest/meta-data/",
        "http://100.100.100.200/latest/meta-data/",
        "http://[fd00:ec2::254]/latest/meta-data/",
        "http://metadata.google.internal/computeMetadata/v1/",
        "http://127.0.0.1:0/capmail/deliver",
    ] {
        let err = private_cfg
            .validate_endpoint_url(blocked_even_private)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                CapMailClientError::SsrfBlocked(_) | CapMailClientError::InvalidInput(_)
            ),
            "expected metadata/port0 rejection for {blocked_even_private}, got {err:?}"
        );
    }
}
