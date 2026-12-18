#[cfg(feature = "requests")]
use super::{test_monarr_config, TempDirGuard};
#[cfg(feature = "requests")]
use crate::runtime::*;
#[cfg(feature = "requests")]
use monarr_arr::ops::seerr::auth::PermissionFlags;
#[cfg(feature = "requests")]
use monarr_core::MonarrEvent;

#[cfg(feature = "requests")]
struct MockPlexTvConfig {
    pin_id: u64,
    pin_code: &'static str,
    allowed_token: &'static str,
    allowed_machine_id: &'static str,
    allowed_server_name: &'static str,
    denied_token: &'static str,
    denied_machine_id: &'static str,
    plex_user_id: u64,
    displayed_title: &'static str,
    email: &'static str,
}

#[cfg(feature = "requests")]
async fn spawn_mock_plex_tv(
    cfg: MockPlexTvConfig,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let MockPlexTvConfig {
        pin_id,
        pin_code,
        allowed_token,
        allowed_machine_id,
        allowed_server_name,
        denied_token,
        denied_machine_id,
        plex_user_id,
        displayed_title,
        email,
    } = cfg;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback mock plex.tv");
    let addr = listener.local_addr().expect("mock plex.tv local addr");
    let handle = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut buf = Vec::with_capacity(2048);
            let mut chunk = [0u8; 1024];
            loop {
                match sock.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() >= 8192 {
                            break;
                        }
                    }
                }
            }
            let req_str = String::from_utf8_lossy(&buf);
            let is_denied_tok = req_str.contains(denied_token);
            let pin_path = format!("/api/v2/pins/{pin_id}");
            let denied_pin_path = format!("/api/v2/pins/{}", pin_id + 100);

            let body = if req_str.contains(&denied_pin_path) {
                json!({
                    "id": pin_id + 100,
                    "code": pin_code,
                    "authToken": denied_token
                })
                .to_string()
            } else if req_str.contains(&pin_path) {
                json!({
                    "id": pin_id,
                    "code": pin_code,
                    "authToken": allowed_token
                })
                .to_string()
            } else if req_str.contains("/api/v2/resources") {
                if is_denied_tok {
                    json!([{
                        "name": "ForeignPlex",
                        "clientIdentifier": denied_machine_id,
                        "provides": "server",
                        "owned": false,
                        "connections": []
                    }])
                    .to_string()
                } else {
                    json!([{
                        "name": allowed_server_name,
                        "clientIdentifier": allowed_machine_id,
                        "provides": "server",
                        "owned": true,
                        "connections": []
                    }])
                    .to_string()
                }
            } else {
                json!({
                    "id": plex_user_id,
                    "username": displayed_title,
                    "title": displayed_title,
                    "email": email
                })
                .to_string()
            };

            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });
    (addr, handle)
}

#[cfg(feature = "requests")]
#[tokio::test]
async fn plex_pin_login_enforces_server_membership_and_isolates_same_display_name_across_servers() {
    let tmp = TempDirGuard::new("monarr-seerr-server-scope");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.general.lock_runtime_mutations = false;
    cfg.modules.requests = true;
    cfg.modules.plex = true;
    cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
    cfg.arr.requests.default_movie_weekly_quota = 1;
    cfg.arr.requests.auto_approve_default = false;
    cfg.arr.requests.auto_approve_movies = false;
    cfg.arr.requests.auto_approve_tv = false;

    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

    // Pre-configure one explicit admin so Plex server owners do not rely on auto-admin.
    let admin = rt
        .seerr_create_user(json!({
            "username": "configured-admin",
            "role": "admin",
            "enabled": true
        }))
        .await
        .expect("create configured admin");
    assert_eq!(admin["role"], json!("admin"));

    // --- Sequential endpoint 1: machine-alpha ---
    rt.config.write().await.plex.machine_id = Some("machine-alpha".to_string());
    let (addr_alpha, srv_alpha) = spawn_mock_plex_tv(MockPlexTvConfig {
        pin_id: 101,
        pin_code: "ALPH",
        allowed_token: "plex-tok-alpha",
        allowed_machine_id: "machine-alpha",
        allowed_server_name: "Plex Alpha",
        denied_token: "plex-tok-foreign-alpha",
        denied_machine_id: "machine-unrelated",
        plex_user_id: 70001,
        displayed_title: "Twin Display",
        email: "twin-alpha@example.invalid",
    })
    .await;
    let base_alpha = format!("http://127.0.0.1:{}", addr_alpha.port());

    // Account without membership on machine-alpha must be rejected before user/session creation.
    let err_alpha = rt
        .seerr_authenticate_local(
            "__plex_pin__",
            &json!({
                "pin_id": 201,
                "code": "ALPH",
                "plex_tv_base_url": base_alpha
            })
            .to_string(),
        )
        .await
        .expect_err("non-member on machine-alpha must be rejected");
    assert!(
        matches!(err_alpha, MonarrError::Policy(ref msg) if msg.contains("does not have access to this Plex server")),
        "expected server membership Policy rejection, got {err_alpha:?}"
    );
    assert_eq!(
        rt.seerr_list_users().await.expect("list users")["count"],
        json!(1)
    );

    // Authorized member on machine-alpha logs in and receives a non-admin requester session.
    let login_alpha = rt
        .seerr_authenticate_local(
            "__plex_pin__",
            &json!({
                "pin_id": 101,
                "code": "ALPH",
                "plex_tv_base_url": base_alpha
            })
            .to_string(),
        )
        .await
        .expect("member login on machine-alpha");
    let user_alpha_id = login_alpha["user"]["id"]
        .as_str()
        .expect("alpha user id")
        .to_string();
    let token_alpha = login_alpha["token"]
        .as_str()
        .expect("alpha session token")
        .to_string();
    assert!(!token_alpha.is_empty());
    assert_eq!(login_alpha["user"]["role"], json!("requester"));
    assert_eq!(login_alpha["user"]["plex_user_id"], json!("70001"));
    assert_eq!(login_alpha["user"]["display_name"], json!("Twin Display"));

    srv_alpha.abort();

    // --- Sequential endpoint 2: machine-beta (shared runtime & database) ---
    rt.config.write().await.plex.machine_id = Some("machine-beta".to_string());
    let (addr_beta, srv_beta) = spawn_mock_plex_tv(MockPlexTvConfig {
        pin_id: 102,
        pin_code: "BETA",
        allowed_token: "plex-tok-beta",
        allowed_machine_id: "machine-beta",
        allowed_server_name: "Plex Beta",
        denied_token: "plex-tok-foreign-beta",
        denied_machine_id: "machine-alpha",
        plex_user_id: 70002,
        displayed_title: "Twin Display",
        email: "twin-beta@example.invalid",
    })
    .await;
    let base_beta = format!("http://127.0.0.1:{}", addr_beta.port());

    // Account with only machine-alpha membership must be rejected on machine-beta.
    let err_beta = rt
        .seerr_authenticate_local(
            "__plex_pin__",
            &json!({
                "pin_id": 202,
                "code": "BETA",
                "plex_tv_base_url": base_beta
            })
            .to_string(),
        )
        .await
        .expect_err("non-member on machine-beta must be rejected");
    assert!(
        matches!(err_beta, MonarrError::Policy(ref msg) if msg.contains("does not have access to this Plex server")),
        "expected server membership Policy rejection on machine-beta, got {err_beta:?}"
    );

    // Authorized member on machine-beta with same displayed title logs in as a distinct user.
    let login_beta = rt
        .seerr_authenticate_local(
            "__plex_pin__",
            &json!({
                "pin_id": 102,
                "code": "BETA",
                "plex_tv_base_url": base_beta
            })
            .to_string(),
        )
        .await
        .expect("member login on machine-beta");
    let user_beta_id = login_beta["user"]["id"]
        .as_str()
        .expect("beta user id")
        .to_string();
    let token_beta = login_beta["token"]
        .as_str()
        .expect("beta session token")
        .to_string();
    assert!(!token_beta.is_empty());
    assert_ne!(token_alpha, token_beta);
    assert_ne!(user_alpha_id, user_beta_id);
    assert_eq!(login_beta["user"]["role"], json!("requester"));
    assert_eq!(login_beta["user"]["plex_user_id"], json!("70002"));
    assert_eq!(login_beta["user"]["display_name"], json!("Twin Display"));
    assert_ne!(
        login_alpha["user"]["username"],
        login_beta["user"]["username"]
    );

    srv_beta.abort();

    // Validate both issued sessions point to their distinct user identities.
    let sess_alpha = rt
        .seerr_validate_session(&token_alpha)
        .await
        .expect("validate alpha session");
    let sess_beta = rt
        .seerr_validate_session(&token_beta)
        .await
        .expect("validate beta session");
    assert_eq!(sess_alpha["valid"], json!(true));
    assert_eq!(sess_beta["valid"], json!(true));
    assert_eq!(sess_alpha["user"]["id"], json!(user_alpha_id));
    assert_eq!(sess_beta["user"]["id"], json!(user_beta_id));

    // Grant 4K request permission ONLY to user_alpha; user_beta must remain denied.
    rt.seerr_update_user(
        &user_alpha_id,
        json!({
            "allow_4k_requests": true,
            "permissions": PermissionFlags::REQUEST.union(PermissionFlags::REQUEST_4K).bits()
        }),
    )
    .await
    .expect("grant 4k permission to alpha");

    let req_alpha = rt
        .seerr_submit_rich_request(json!({
            "user_id": user_alpha_id,
            "kind": "movie",
            "title": "Alpha 4K Film",
            "tmdb_id": 88001,
            "is_4k": true
        }))
        .await
        .expect("alpha 4k request succeeds");
    let req_alpha_id = req_alpha["id"].as_str().expect("alpha req id").to_string();
    assert_eq!(req_alpha["user_id"], json!(user_alpha_id));

    let beta_4k_err = rt
        .seerr_submit_rich_request(json!({
            "user_id": user_beta_id,
            "kind": "movie",
            "title": "Beta 4K Film",
            "tmdb_id": 88002,
            "is_4k": true
        }))
        .await
        .expect_err("beta must not inherit alpha 4k permission");
    assert!(
        matches!(beta_4k_err, MonarrError::Policy(_)),
        "expected Policy 4k denial for beta, got {beta_4k_err:?}"
    );

    // Alpha has exhausted its weekly movie quota (1), while beta still has full quota (1).
    let quota_alpha_after_1 = rt
        .seerr_user_quota(&user_alpha_id)
        .await
        .expect("alpha quota");
    let quota_beta_before = rt
        .seerr_user_quota(&user_beta_id)
        .await
        .expect("beta quota before submit");
    assert_eq!(quota_alpha_after_1["movie_used"], json!(1));
    assert_eq!(quota_alpha_after_1["movie_remaining"], json!(0));
    assert_eq!(quota_beta_before["movie_used"], json!(0));
    assert_eq!(quota_beta_before["movie_remaining"], json!(1));

    let alpha_quota_err = rt
        .seerr_submit_rich_request(json!({
            "user_id": user_alpha_id,
            "kind": "movie",
            "title": "Alpha Second Film",
            "tmdb_id": 88004,
            "is_4k": false
        }))
        .await
        .expect_err("alpha second movie request must hit quota");
    assert!(
        matches!(alpha_quota_err, MonarrError::Policy(_)),
        "expected Policy quota error for alpha, got {alpha_quota_err:?}"
    );

    let req_beta = rt
        .seerr_submit_rich_request(json!({
            "user_id": user_beta_id,
            "kind": "movie",
            "title": "Beta Standard Film",
            "tmdb_id": 88003,
            "is_4k": false
        }))
        .await
        .expect("beta standard movie request succeeds under independent quota");
    let req_beta_id = req_beta["id"].as_str().expect("beta req id").to_string();
    assert_ne!(req_alpha_id, req_beta_id);
    assert_eq!(req_beta["user_id"], json!(user_beta_id));

    let quota_beta_after_1 = rt
        .seerr_user_quota(&user_beta_id)
        .await
        .expect("beta quota after submit");
    assert_eq!(quota_beta_after_1["movie_used"], json!(1));
    assert_eq!(quota_beta_after_1["movie_remaining"], json!(0));

    // User-scoped request reads must return only each user's own request ID.
    let snap_alpha = rt
        .seerr_compat_user_request_snapshot(&user_alpha_id)
        .await
        .expect("alpha user request snapshot");
    let snap_beta = rt
        .seerr_compat_user_request_snapshot(&user_beta_id)
        .await
        .expect("beta user request snapshot");
    let arr_alpha = snap_alpha.as_array().expect("alpha snapshot array");
    let arr_beta = snap_beta.as_array().expect("beta snapshot array");
    assert_eq!(arr_alpha.len(), 1);
    assert_eq!(arr_beta.len(), 1);
    assert_eq!(arr_alpha[0]["id"], json!(req_alpha_id));
    assert_eq!(arr_beta[0]["id"], json!(req_beta_id));

    // Same display name must not grant cross-user delete permission.
    let cross_del_err = rt
        .submit_request(json!({
            "__action": "delete_as",
            "request_id": req_alpha_id,
            "actor_user_id": user_beta_id,
            "is_admin": false
        }))
        .await
        .expect_err("beta must not delete alpha's request");
    assert!(
        matches!(cross_del_err, MonarrError::Policy(_)),
        "expected Policy delete denial, got {cross_del_err:?}"
    );

    rt.shutdown(std::time::Duration::from_secs(3)).await;
}

#[cfg(feature = "requests")]
fn extract_reset_token_from_smtp_data(raw_data: &str) -> String {
    use base64::engine::general_purpose::STANDARD as B64;
    use base64::Engine as _;

    let try_find = |text: &str| -> Option<String> {
        let after = text.split("/reset-password/").nth(1)?;
        let tok = after
            .split(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == '<')
            .next()
            .unwrap_or("")
            .trim()
            .to_string();
        if tok.is_empty() {
            None
        } else {
            Some(tok)
        }
    };

    if let Some(tok) = try_find(raw_data) {
        return tok;
    }
    let normalized = raw_data.replace("\r\n", "\n");
    for section in normalized.split("\n\n") {
        let candidate_b64: String = section
            .lines()
            .take_while(|l| !l.starts_with("--"))
            .flat_map(|l| l.trim().chars())
            .filter(|c| !c.is_whitespace())
            .collect();
        if candidate_b64.len() >= 16 {
            if let Ok(decoded) = B64.decode(candidate_b64.as_bytes()) {
                if let Ok(text) = String::from_utf8(decoded) {
                    if let Some(tok) = try_find(&text) {
                        return tok;
                    }
                }
            }
        }
    }
    panic!("email body must contain /reset-password/<token>");
}

#[cfg(feature = "requests")]
async fn spawn_disposable_reset_smtp_sink(
    reject_delivery: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> (
    u16,
    std::sync::Arc<tokio::sync::Mutex<Vec<(String, String)>>>,
    tokio::task::JoinHandle<()>,
) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback reset SMTP sink");
    let port = listener.local_addr().expect("smtp addr").port();
    let captured = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));
    let captured_clone = std::sync::Arc::clone(&captured);

    let handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let reject = std::sync::Arc::clone(&reject_delivery);
            let out = std::sync::Arc::clone(&captured_clone);
            tokio::spawn(async move {
                let (rd, mut wr) = tokio::io::split(stream);
                let mut reader = BufReader::new(rd);
                let _ = wr.write_all(b"220 127.0.0.1 MockResetSMTP\r\n").await;
                let mut rcpt = String::new();
                let mut data_buf = String::new();
                let mut in_data = false;
                let mut line = String::new();
                loop {
                    line.clear();
                    let Ok(n) = reader.read_line(&mut line).await else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    if in_data {
                        if line.trim_end_matches(['\r', '\n']) == "." {
                            in_data = false;
                            if reject.load(std::sync::atomic::Ordering::SeqCst) {
                                let _ = wr
                                    .write_all(b"550 5.7.1 disposable sink rejected message\r\n")
                                    .await;
                            } else {
                                out.lock().await.push((rcpt.clone(), data_buf.clone()));
                                let _ = wr.write_all(b"250 Queued\r\n").await;
                            }
                        } else {
                            data_buf.push_str(&line);
                        }
                        continue;
                    }
                    let upper = line.to_ascii_uppercase();
                    if upper.starts_with("EHLO") || upper.starts_with("HELO") {
                        let _ = wr.write_all(b"250-127.0.0.1\r\n250 AUTH PLAIN\r\n").await;
                    } else if upper.starts_with("AUTH PLAIN") {
                        let _ = wr.write_all(b"235 Auth OK\r\n").await;
                    } else if upper.starts_with("MAIL FROM:") {
                        let _ = wr.write_all(b"250 OK\r\n").await;
                    } else if upper.starts_with("RCPT TO:") {
                        rcpt = line[8..]
                            .trim()
                            .trim_matches(['<', '>', '\r', '\n'])
                            .to_string();
                        let _ = wr.write_all(b"250 OK\r\n").await;
                    } else if upper.starts_with("DATA") {
                        data_buf.clear();
                        in_data = true;
                        let _ = wr.write_all(b"354 End data with .\r\n").await;
                    } else if upper.starts_with("QUIT") {
                        let _ = wr.write_all(b"221 Bye\r\n").await;
                        break;
                    } else {
                        let _ = wr.write_all(b"250 OK\r\n").await;
                    }
                }
            });
        }
    });

    (port, captured, handle)
}

#[cfg(feature = "requests")]
#[tokio::test]
async fn p08a_password_reset_delivery_uses_disposable_sink_and_enforces_binding_one_use_and_revocation(
) {
    let tmp = TempDirGuard::new("monarr-seerr-pw-reset-delivery");
    let reject = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (smtp_port, captured, smtp_handle) =
        spawn_disposable_reset_smtp_sink(std::sync::Arc::clone(&reject)).await;

    let mut cfg = test_monarr_config(&tmp.0);
    cfg.general.lock_runtime_mutations = false;
    cfg.modules.requests = true;
    cfg.email = monarr_core::config::EmailConfig {
        enabled: true,
        mode: "smtp".into(),
        address: Some("noreply@example.test".into()),
        smtp_host: Some("127.0.0.1".into()),
        smtp_port,
        smtp_tls: false,
        username: Some("noreply@example.test".into()),
        password: Some(monarr_core::SecretString::from("disposable-smtp-pass")),
        ..Default::default()
    };

    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");
    let mut rx = rt.events.subscribe();

    let alpha = rt
        .seerr_create_user(json!({
            "username": "w13-reset-alpha",
            "email": "w13-reset-alpha@example.test",
            "password": "InitialPass#1",
            "role": "requester",
            "enabled": true
        }))
        .await
        .expect("create alpha user");
    let alpha_id = alpha["id"].as_str().unwrap().to_string();

    let beta = rt
        .seerr_create_user(json!({
            "username": "w13-reset-beta",
            "email": "w13-reset-beta@example.test",
            "password": "BetaPass#1",
            "role": "requester",
            "enabled": true
        }))
        .await
        .expect("create beta user");
    assert_ne!(beta["id"], alpha["id"]);

    let alpha_login = rt
        .seerr_authenticate_local("w13-reset-alpha", "InitialPass#1")
        .await
        .expect("alpha initial login");
    let old_sess_tok = alpha_login["token"].as_str().unwrap().to_string();
    assert_eq!(
        rt.seerr_validate_session(&old_sess_tok).await.unwrap()["valid"],
        json!(true)
    );

    // Unknown email produces uniform public outcome with zero SMTP messages.
    let unknown_resp = rt
        .seerr_request_password_reset("nobody-w13@example.test")
        .await
        .expect("unknown email stays uniform ok");
    assert_eq!(unknown_resp, json!({ "status": "ok" }));
    assert!(captured.lock().await.is_empty());

    // Valid email issues hashed reset token and delivers via disposable local SMTP sink.
    let req_resp = rt
        .seerr_request_password_reset("  W13-RESET-ALPHA@example.test ")
        .await
        .expect("reset delivery succeeds via loopback sink");
    assert_eq!(req_resp, json!({ "status": "ok" }));

    let delivered = captured.lock().await.clone();
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].0, "w13-reset-alpha@example.test");
    let raw_token = extract_reset_token_from_smtp_data(&delivered[0].1);
    assert!(raw_token.len() >= 16);

    // Token must never be stored in plaintext anywhere in kv_settings or published events.
    let token_in_kv: i64 = rt
        .db
        .with_conn({
            let tok = raw_token.clone();
            move |conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM kv_settings WHERE key LIKE ?1 OR value_json LIKE ?1",
                    [format!("%{tok}%")],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            }
        })
        .await
        .unwrap();
    assert_eq!(
        token_in_kv, 0,
        "plaintext reset token leaked into kv_settings"
    );

    let delivery_audit = rt
        .db
        .get_kv(&format!("seerr.password_reset.delivery.{alpha_id}"))
        .await
        .unwrap()
        .expect("private delivery receipt persisted");
    assert_eq!(delivery_audit["status"], json!("sent"));
    assert_eq!(delivery_audit["user_id"], json!(alpha_id));
    let digest = delivery_audit["token_digest"].as_str().unwrap();
    assert_eq!(digest.len(), 64);
    assert_ne!(digest, raw_token);

    let mut saw_sent_event = false;
    while let Ok(ev) = rx.try_recv() {
        let dbg = format!("{ev:?}");
        assert!(!dbg.contains(&raw_token), "event must not carry raw token");
        if matches!(
            ev,
            MonarrEvent::NotificationDispatched { ref event_kind, .. }
                if event_kind == "password_reset.delivery_sent"
        ) {
            saw_sent_event = true;
        }
    }
    assert!(
        saw_sent_event,
        "expected password_reset.delivery_sent event"
    );

    // Confirming reset rotates password strictly for alpha, revokes existing sessions, and enforces one-use.
    let confirm_resp = rt
        .seerr_confirm_password_reset(&raw_token, "UpdatedPass#2")
        .await
        .expect("confirm reset succeeds");
    assert_eq!(confirm_resp, json!({ "status": "ok" }));

    assert_eq!(
        rt.seerr_validate_session(&old_sess_tok).await.unwrap()["valid"],
        json!(false),
        "existing sessions must be revoked immediately upon password reset"
    );
    assert!(
        rt.seerr_authenticate_local("w13-reset-alpha", "InitialPass#1")
            .await
            .is_err(),
        "old password must be rejected after reset"
    );
    let new_login = rt
        .seerr_authenticate_local("w13-reset-alpha", "UpdatedPass#2")
        .await
        .expect("new password logs in");
    assert_eq!(new_login["user"]["id"], json!(alpha_id));

    // Beta's account and password remain isolated and unaffected.
    assert!(
        rt.seerr_authenticate_local("w13-reset-beta", "UpdatedPass#2")
            .await
            .is_err(),
        "alpha reset must never affect beta"
    );
    rt.seerr_authenticate_local("w13-reset-beta", "BetaPass#1")
        .await
        .expect("beta password stays intact");

    // Token reuse fails closed.
    assert!(
        rt.seerr_confirm_password_reset(&raw_token, "ThirdPass#3")
            .await
            .is_err(),
        "reset token must be single-use"
    );

    // Failed SMTP delivery exposes private failure audit and revokes the undelivered token.
    reject.store(true, std::sync::atomic::Ordering::SeqCst);
    let failed_delivery = rt
        .seerr_request_password_reset("w13-reset-alpha@example.test")
        .await
        .expect_err("broken SMTP sink must fail cp_seerr_request_password_reset privately");
    assert!(!failed_delivery.to_string().is_empty());

    let fail_audit = rt
        .db
        .get_kv(&format!("seerr.password_reset.delivery.{alpha_id}"))
        .await
        .unwrap()
        .expect("private failure receipt persisted");
    assert_eq!(fail_audit["status"], json!("failed"));
    assert!(fail_audit["error"].as_str().is_some_and(|s| !s.is_empty()));

    let active_idx = rt
        .db
        .get_kv(&monarr_arr::ops::seerr::AuthService::password_reset_user_index_kv_key(&alpha_id))
        .await
        .unwrap();
    assert!(
        active_idx.is_none(),
        "failed delivery must revoke undelivered token index"
    );

    // Disabled SMTP transport fails closed cleanly with private failure record.
    rt.config.write().await.email.enabled = false;
    assert!(rt
        .seerr_request_password_reset("w13-reset-alpha@example.test")
        .await
        .is_err());

    smtp_handle.abort();
    rt.shutdown(std::time::Duration::from_secs(3)).await;
}

#[cfg(feature = "requests")]
#[tokio::test]
async fn p08a_password_reset_delayed_failure_race_preserves_newer_delivery_and_email_binding() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let tmp = TempDirGuard::new("monarr-seerr-pw-reset-race");
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind race SMTP sink");
    let smtp_port = listener.local_addr().unwrap().port();

    let conn_seq = std::sync::Arc::new(AtomicUsize::new(0));
    let conn1_in_data = std::sync::Arc::new(tokio::sync::Notify::new());
    let release_conn1 = std::sync::Arc::new(tokio::sync::Notify::new());
    let captured = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::<(usize, String)>::new()));

    let conn_seq_srv = std::sync::Arc::clone(&conn_seq);
    let conn1_in_data_srv = std::sync::Arc::clone(&conn1_in_data);
    let release_conn1_srv = std::sync::Arc::clone(&release_conn1);
    let captured_srv = std::sync::Arc::clone(&captured);

    let smtp_handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let seq = conn_seq_srv.fetch_add(1, Ordering::SeqCst) + 1;
            let entered = std::sync::Arc::clone(&conn1_in_data_srv);
            let release = std::sync::Arc::clone(&release_conn1_srv);
            let out = std::sync::Arc::clone(&captured_srv);
            tokio::spawn(async move {
                let (rd, mut wr) = tokio::io::split(stream);
                let mut reader = BufReader::new(rd);
                let _ = wr.write_all(b"220 127.0.0.1 RaceSMTP\r\n").await;
                let mut data_buf = String::new();
                let mut in_data = false;
                let mut line = String::new();
                loop {
                    line.clear();
                    let Ok(n) = reader.read_line(&mut line).await else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    if in_data {
                        if line.trim_end_matches(['\r', '\n']) == "." {
                            in_data = false;
                            out.lock().await.push((seq, data_buf.clone()));
                            if seq == 1 {
                                // Signal connection 1 has received email 1, then stall until released and fail.
                                entered.notify_one();
                                release.notified().await;
                                let _ = wr
                                    .write_all(b"550 5.7.1 delayed connection 1 SMTP reject\r\n")
                                    .await;
                            } else {
                                let _ = wr.write_all(b"250 Queued newer token\r\n").await;
                            }
                        } else {
                            data_buf.push_str(&line);
                        }
                        continue;
                    }
                    let upper = line.to_ascii_uppercase();
                    if upper.starts_with("EHLO") || upper.starts_with("HELO") {
                        let _ = wr.write_all(b"250-127.0.0.1\r\n250 AUTH PLAIN\r\n").await;
                    } else if upper.starts_with("AUTH PLAIN") {
                        let _ = wr.write_all(b"235 Auth OK\r\n").await;
                    } else if upper.starts_with("DATA") {
                        data_buf.clear();
                        in_data = true;
                        let _ = wr.write_all(b"354 End data with .\r\n").await;
                    } else if upper.starts_with("QUIT") {
                        let _ = wr.write_all(b"221 Bye\r\n").await;
                        break;
                    } else {
                        let _ = wr.write_all(b"250 OK\r\n").await;
                    }
                }
            });
        }
    });

    let mut cfg = test_monarr_config(&tmp.0);
    cfg.general.lock_runtime_mutations = false;
    cfg.modules.requests = true;
    cfg.email = monarr_core::config::EmailConfig {
        enabled: true,
        mode: "smtp".into(),
        address: Some("noreply@example.test".into()),
        smtp_host: Some("127.0.0.1".into()),
        smtp_port,
        smtp_tls: false,
        username: Some("noreply@example.test".into()),
        password: Some(monarr_core::SecretString::from("race-smtp-pass")),
        ..Default::default()
    };

    let rt = std::sync::Arc::new(MonarrRuntime::build(cfg).await.expect("build runtime"));
    let user = rt
        .seerr_create_user(json!({
            "username": "w13-race-user",
            "email": "w13-race@example.test",
            "password": "RaceInitial#1",
            "role": "requester",
            "enabled": true
        }))
        .await
        .expect("create race user");
    let uid = user["id"].as_str().unwrap().to_string();

    let sess_login = rt
        .seerr_authenticate_local("w13-race-user", "RaceInitial#1")
        .await
        .expect("login race user");
    let old_sess = sess_login["token"].as_str().unwrap().to_string();

    // Start delayed request 1; wait until its SMTP connection reaches end of DATA.
    let rt1 = std::sync::Arc::clone(&rt);
    let task1 = tokio::spawn(async move {
        rt1.seerr_request_password_reset("w13-race@example.test")
            .await
    });
    conn1_in_data.notified().await;

    // While request 1 is stalled before failure, request 2 succeeds for the same user.
    let res2 = rt
        .seerr_request_password_reset("w13-race@example.test")
        .await
        .expect("newer delivery must succeed");
    assert_eq!(res2, json!({ "status": "ok" }));

    // Now release connection 1 so its delayed SMTP fails AFTER request 2 succeeded.
    release_conn1.notify_one();
    let res1 = task1.await.expect("join task1");
    assert!(res1.is_err(), "delayed SMTP failure must return Err");

    let mails = captured.lock().await.clone();
    assert_eq!(mails.len(), 2);
    let extract_tok = |body: &str| -> String { extract_reset_token_from_smtp_data(body) };
    let tok_1 = mails
        .iter()
        .find(|(seq, _)| *seq == 1)
        .map(|(_, b)| extract_tok(b))
        .unwrap();
    let tok_2 = mails
        .iter()
        .find(|(seq, _)| *seq == 2)
        .map(|(_, b)| extract_tok(b))
        .unwrap();
    assert_ne!(tok_1, tok_2);

    // Delayed failure of attempt 1 must NOT overwrite newer "sent" delivery summary.
    let summary = rt
        .db
        .get_kv(&format!("seerr.password_reset.delivery.{uid}"))
        .await
        .unwrap()
        .expect("delivery summary must remain");
    assert_eq!(summary["status"], json!("sent"));

    // Only token 2 is valid (strictly once), and confirming revokes old_sess.
    assert!(
        rt.seerr_confirm_password_reset(&tok_1, "StaleFail#1")
            .await
            .is_err(),
        "stale token 1 must not be redeemable"
    );
    rt.seerr_confirm_password_reset(&tok_2, "RaceUpdated#2")
        .await
        .expect("token 2 must remain valid after older delayed failure");
    assert_eq!(
        rt.seerr_validate_session(&old_sess).await.unwrap()["valid"],
        json!(false),
        "old sessions must be revoked upon reset completion"
    );
    assert!(
        rt.seerr_confirm_password_reset(&tok_2, "ReplayPass#3")
            .await
            .is_err(),
        "token 2 must be single-use"
    );

    // Recipient binding check at redemption: changing account email invalidates unconsumed token.
    rt.seerr_request_password_reset("w13-race@example.test")
        .await
        .expect("issue bound reset before email change");
    let tok_3 = {
        let m = captured.lock().await;
        extract_tok(&m.last().unwrap().1)
    };
    rt.seerr_update_user(&uid, json!({ "email": "w13-race-moved@example.test" }))
        .await
        .expect("change user email");
    assert!(
        rt.seerr_confirm_password_reset(&tok_3, "MovedEmailPass#4")
            .await
            .is_err(),
        "reset token must fail closed when account email changed before redemption"
    );

    // Ensure zero plaintext tokens leaked into kv_settings.
    for raw in [&tok_1, &tok_2, &tok_3] {
        let count: i64 = rt
            .db
            .with_conn({
                let t = raw.clone();
                move |conn| {
                    conn.query_row(
                        "SELECT COUNT(*) FROM kv_settings WHERE key LIKE ?1 OR value_json LIKE ?1",
                        [format!("%{t}%")],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))
                }
            })
            .await
            .unwrap();
        assert_eq!(count, 0, "plaintext reset token persisted in kv_settings");
    }

    smtp_handle.abort();
    rt.shutdown(std::time::Duration::from_secs(3)).await;
}

#[cfg(feature = "requests")]
async fn spawn_mock_jellyfin_server(
    server_id: &'static str,
    user_id: &'static str,
    username: &'static str,
    secret_password: &'static str,
    issued_token: &'static str,
) -> (String, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback mock jellyfin");
    let addr = listener.local_addr().unwrap();
    let base_url = format!("http://127.0.0.1:{}", addr.port());

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 8192];
                let Ok(n) = stream.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let raw = String::from_utf8_lossy(&buf[..n]);
                let mut lines = raw.lines();
                let req_line = lines.next().unwrap_or("");
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("");
                let path = parts.next().unwrap_or("");
                let body_str = raw.split("\r\n\r\n").nth(1).unwrap_or("");

                let (status, resp_body) = if method == "GET" && path == "/System/Info/Public" {
                    (
                        "200 OK",
                        serde_json::json!({
                            "Id": server_id,
                            "ServerName": format!("MockJF-{server_id}"),
                            "Version": "10.9.0"
                        })
                        .to_string(),
                    )
                } else if method == "POST"
                    && path.strip_prefix('/') == Some("Users/AuthenticateByName")
                {
                    let parsed: serde_json::Value =
                        serde_json::from_str(body_str).unwrap_or_else(|_| json!({}));
                    let req_user = parsed
                        .get("Username")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let req_pw = parsed.get("Pw").and_then(|v| v.as_str()).unwrap_or("");
                    if req_user == username && req_pw == secret_password {
                        (
                            "200 OK",
                            serde_json::json!({
                                "User": {
                                    "Id": user_id,
                                    "Name": username,
                                    "Policy": { "IsAdministrator": true }
                                },
                                "AccessToken": issued_token,
                                "ServerId": server_id
                            })
                            .to_string(),
                        )
                    } else {
                        (
                            "401 Unauthorized",
                            serde_json::json!({ "error": "invalid credentials" }).to_string(),
                        )
                    }
                } else if method == "GET" && path == "/Users" {
                    (
                        "200 OK",
                        serde_json::json!([
                            {
                                "Id": user_id,
                                "Name": username,
                                "Policy": { "IsAdministrator": true }
                            },
                            {
                                "Id": format!("{user_id}-extra"),
                                "Name": format!("{username}-extra-{server_id}"),
                                "Policy": { "IsAdministrator": true }
                            }
                        ])
                        .to_string(),
                    )
                } else {
                    (
                        "404 Not Found",
                        serde_json::json!({ "error": "not found" }).to_string(),
                    )
                };

                let http = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(http.as_bytes()).await;
            });
        }
    });

    (base_url, handle)
}

#[cfg(feature = "requests")]
#[tokio::test]
async fn p08a_jellyfin_multi_server_collision_linked_accounts_and_import_isolation() {
    let tmp = TempDirGuard::new("monarr-seerr-jf-multi");
    let (jf_alpha_url, jf_alpha_h) = spawn_mock_jellyfin_server(
        "jf-alpha",
        "jf-user-101",
        "twin-jf",
        "AlphaPass!1",
        "jf-secret-token-alpha",
    )
    .await;
    let (jf_beta_url, jf_beta_h) = spawn_mock_jellyfin_server(
        "jf-beta",
        "jf-user-101",
        "twin-jf",
        "BetaPass!2",
        "jf-secret-token-beta",
    )
    .await;

    let mut cfg = test_monarr_config(&tmp.0);
    cfg.general.lock_runtime_mutations = false;
    cfg.modules.requests = true;
    let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

    rt.db
        .set_kv(
            "seerr.settings.jellyfin",
            &serde_json::json!([
                { "hostname": jf_alpha_url, "serverId": "jf-alpha", "autoCreate": false },
                { "hostname": jf_beta_url, "serverId": "jf-beta", "autoCreate": true }
            ]),
        )
        .await
        .expect("store jellyfin settings");

    // 1) autoCreate=false fails closed on first login for jf-alpha (no user created).
    assert!(
        rt.seerr_authenticate_plex(serde_json::json!({
            "__action": "authenticate_jellyfin",
            "hostname": jf_alpha_url,
            "serverId": "jf-alpha",
            "username": "twin-jf",
            "password": "AlphaPass!1"
        }))
        .await
        .is_err(),
        "jf-alpha autoCreate=false must reject unlinked first login"
    );

    // 2) autoCreate=true succeeds on jf-beta -> creates Requester (NEVER Admin despite Policy.IsAdministrator=true).
    let beta_login = rt
        .seerr_authenticate_plex(serde_json::json!({
            "__action": "authenticate_jellyfin",
            "hostname": jf_beta_url,
            "serverId": "jf-beta",
            "username": "twin-jf",
            "password": "BetaPass!2"
        }))
        .await
        .expect("jf-beta autoCreate=true login succeeds");
    assert_eq!(beta_login["user"]["role"], json!("requester"));
    assert_eq!(beta_login["server_instance"], json!("jf-beta"));
    let beta_uid = beta_login["user"]["id"].as_str().unwrap().to_string();

    // 3) Separate user Alice links identical (jf-user-101, twin-jf) on jf-alpha without collision.
    let alice = rt
        .seerr_create_user(serde_json::json!({
            "username": "w13-jf-alice",
            "email": "w13-jf-alice@example.test",
            "password": "AlicePass!1",
            "role": "requester",
            "enabled": true
        }))
        .await
        .expect("create alice");
    let alice_id = alice["id"].as_str().unwrap().to_string();

    let linked = rt
        .seerr_user_settings_update(
            &alice_id,
            "linked_accounts_jellyfin_link",
            serde_json::json!({
                "hostname": jf_alpha_url,
                "serverId": "jf-alpha",
                "username": "twin-jf",
                "password": "AlphaPass!1"
            }),
            false,
        )
        .await
        .expect("link jf-alpha to alice");
    assert_eq!(linked["linked"], json!(true));
    assert_eq!(linked["serverId"], json!("jf-alpha"));

    // Logins disambiguate strictly by (provider, server_instance, remote_user_id).
    let alpha_login = rt
        .seerr_authenticate_plex(serde_json::json!({
            "__action": "authenticate_jellyfin",
            "hostname": jf_alpha_url,
            "serverId": "jf-alpha",
            "username": "twin-jf",
            "password": "AlphaPass!1"
        }))
        .await
        .expect("login via linked jf-alpha");
    assert_eq!(alpha_login["user"]["id"], json!(alice_id));

    let beta_relogin = rt
        .seerr_authenticate_plex(serde_json::json!({
            "__action": "authenticate_jellyfin",
            "hostname": jf_beta_url,
            "serverId": "jf-beta",
            "username": "twin-jf",
            "password": "BetaPass!2"
        }))
        .await
        .expect("login via jf-beta stays bound to beta user");
    assert_eq!(beta_relogin["user"]["id"], json!(beta_uid));
    assert_ne!(beta_uid, alice_id);

    // 4) Cross-user hijack attempt on (jellyfin, jf-alpha, jf-user-101) fails closed.
    assert!(
        rt.seerr_user_settings_update(
            &beta_uid,
            "linked_accounts_jellyfin_link",
            serde_json::json!({
                "hostname": jf_alpha_url,
                "serverId": "jf-alpha",
                "username": "twin-jf",
                "password": "AlphaPass!1"
            }),
            false,
        )
        .await
        .is_err(),
        "hijacking alice's bound jf-alpha identity must fail"
    );

    // 5) Admin import_from_jellyfin creates unlinked user strictly as Requester (never Admin) and skips already-linked.
    let imported = rt
        .seerr_user_settings_update(
            "__import__",
            "import_from_jellyfin",
            serde_json::json!({
                "hostname": jf_alpha_url,
                "serverId": "jf-alpha",
                "apiKey": "jf-admin-key-test"
            }),
            true,
        )
        .await
        .expect("import_from_jellyfin");
    assert_eq!(imported["imported"], json!(1));
    assert_eq!(imported["skipped"], json!(1));
    assert_eq!(imported["users"][0]["role"], json!("requester"));

    // 6) Unlink removes alice's jf-alpha binding so subsequent jf-alpha autoCreate=false login fails closed.
    let unlinked = rt
        .seerr_user_settings_update(
            &alice_id,
            "linked_accounts_jellyfin_unlink",
            serde_json::json!({
                "serverId": "jf-alpha"
            }),
            false,
        )
        .await
        .expect("unlink jf-alpha");
    assert_eq!(unlinked["unlinked"], json!(true));
    assert!(
        rt.seerr_authenticate_plex(serde_json::json!({
            "__action": "authenticate_jellyfin",
            "hostname": jf_alpha_url,
            "serverId": "jf-alpha",
            "username": "twin-jf",
            "password": "AlphaPass!1"
        }))
        .await
        .is_err(),
        "unlinked jf-alpha login must fail when autoCreate=false"
    );

    // 7) External tokens never leak into kv_settings.
    let leaked_toks: i64 = rt
        .db
        .with_conn(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM kv_settings WHERE value_json LIKE '%jf-secret-token-%' OR value_json LIKE '%jf-admin-key-test%'",
                [],
                |r| r.get(0),
            )
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
    assert_eq!(leaked_toks, 0);

    jf_alpha_h.abort();
    jf_beta_h.abort();
    rt.shutdown(std::time::Duration::from_secs(3)).await;
}

#[cfg(all(feature = "requests", feature = "web"))]
#[tokio::test]
async fn w13_http_scoped_invite_requires_verified_membership_before_atomic_redemption() {
    use monarr_web::{WebAppState, WebServerModule};
    use std::time::Duration;

    let tmp = TempDirGuard::new("monarr-w13-invites");
    let mut cfg = test_monarr_config(&tmp.0);
    cfg.general.lock_runtime_mutations = false;
    cfg.modules.requests = true;
    cfg.modules.web = true;
    cfg.web.bind_addr = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .to_string();
    cfg.web.auth_token = Some(SecretString::new("test-invite-admin"));
    cfg.web.assistant_url = Some("http://127.0.0.1:9".into());
    let base = format!("http://{}", cfg.web.bind_addr);
    let rt = MonarrRuntime::build(cfg.clone()).await.unwrap();
    let (jf_url, jf_server) = spawn_mock_jellyfin_server(
        "jf-alpha",
        "immutable-1",
        "alice",
        "alpha-password",
        "only-for-jellyfin",
    )
    .await;
    rt.db
        .set_kv(
            "seerr.settings.jellyfin",
            &json!([
                {"hostname": jf_url, "serverId": "jf-alpha", "autoCreate":false}
            ]),
        )
        .await
        .unwrap();
    let web = WebServerModule::with_live_config(
        WebAppState {
            cfg: cfg.web,
            control: rt.clone(),
            mcp: None,
            events: rt.events.clone(),
        },
        None,
        rt.live_web_cfg.clone(),
    );
    let cancel = CancellationToken::new();
    let stop = cancel.clone();
    let server = tokio::spawn(async move { monarr_core::Module::run(&web, stop).await });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if client.get(format!("{base}/healthz")).send().await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let create = format!("{base}/api/v1/auth/invites");
    let redeem = format!("{base}/api/v1/auth/invite/redeem");
    let scope = json!({"provider":"jellyfin","server_instance":"jf-alpha","allow_playback":true});
    let send = |body: Value| {
        client
            .post(&create)
            .bearer_auth("test-invite-admin")
            .json(&body)
            .send()
    };
    assert!(send(json!({"scope":{"misspelled_server":"jf-alpha"}}))
        .await
        .unwrap()
        .status()
        .is_client_error());
    let resp = send(json!({"role":"requester", "scope":scope, "max_uses":1}))
        .await
        .unwrap();
    assert_eq!(resp.status(), 201);
    let invite: Value = resp.json().await.unwrap();
    assert_eq!(invite["scope"], scope);
    let code = invite["code"].as_str().unwrap();
    assert!(rt.redeem_invite(code).await.is_err());
    let forged = json!({"code":code, "username":"alice", "provider":"jellyfin", "server_instance":"jf-alpha", "remote_user_id":"immutable-1"});
    assert!(client
        .post(&redeem)
        .json(&forged)
        .send()
        .await
        .unwrap()
        .status()
        .is_client_error());
    let mut body = json!({"code":code, "username":"alice", "jellyfin":{"serverId":"jf-alpha", "password":"alpha-password"},"remote_user_id":"wrong"});
    assert!(client
        .post(&redeem)
        .json(&body)
        .send()
        .await
        .unwrap()
        .status()
        .is_client_error());
    assert_eq!(
        rt.auth_service
            .get_invite_by_code(code)
            .await
            .unwrap()
            .unwrap()
            .uses,
        0
    );
    body["remote_user_id"] = json!("immutable-1");
    let resp = client.post(&redeem).json(&body).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let redeemed: Value = resp.json().await.unwrap();
    assert_eq!(redeemed["invite"]["uses"], 1);
    assert_eq!(redeemed["invite"]["scope"], scope);
    assert_eq!(redeemed["user"]["role"], "requester");
    assert_eq!(redeemed["user"]["auth_provider"], "jellyfin");
    let user = rt
        .auth_service
        .get_user_by_external_identity(
            monarr_arr::ops::seerr::ExternalAuthProvider::Jellyfin,
            "jf-alpha",
            "immutable-1",
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(redeemed["user"]["id"], user.id);
    assert!(user.can_playback());
    assert!(client
        .post(&redeem)
        .json(&body)
        .send()
        .await
        .unwrap()
        .status()
        .is_client_error());
    let legacy = rt
        .create_invite(json!({"server_instance":"jf-alpha","provider":"jellyfin"}))
        .await
        .unwrap();
    assert_eq!(legacy["scope"]["server_instance"], "jf-alpha");
    assert!(rt
        .redeem_invite(legacy["code"].as_str().unwrap())
        .await
        .is_err());
    cancel.cancel();
    server.await.unwrap().unwrap();
    jf_server.abort();
    rt.shutdown(Duration::from_secs(3)).await;
}
