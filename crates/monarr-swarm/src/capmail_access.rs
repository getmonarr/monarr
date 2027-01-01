//! Read-only mailbox access check. This path does not run mailbox sync,
//! send beacons, keep message headers, or follow provider-supplied URLs.
use super::*;

pub async fn verify_mailbox_access(
    server: &str,
    pin: &str,
    mailbox: &str,
    bearer: &SecretString,
) -> Result<()> {
    verify_mailbox_access_with_builder(server, pin, mailbox, bearer, Client::builder()).await
}

/// Verify using a trusted embedding application's TLS roots and name overrides.
/// Never construct the builder from mailbox or request data. Default access
/// uses platform roots and a public-only resolver via [`verify_mailbox_access`].
/// A locally provisioned gateway pins one hostname to a private TLS listener.
/// The fixed transport policy still disallows redirects, proxies and HTTP.
pub async fn verify_mailbox_access_with_builder(
    server: &str,
    pin: &str,
    mailbox: &str,
    bearer: &SecretString,
    builder: reqwest::ClientBuilder,
) -> Result<()> {
    let url = validate_server_url(server, false)?;
    let http = configure_http_client(builder, false)?;
    check(url, pin, mailbox, bearer, &http).await
}

async fn check(
    mut url: Url,
    pin: &str,
    mailbox: &str,
    bearer: &SecretString,
    http: &Client,
) -> Result<()> {
    let bad = || policy("CAPMail mailbox verification failed");
    if url.query().is_some()
        || url.fragment().is_some()
        || !valid_email_address(mailbox)
        || mailbox != mailbox.trim().to_ascii_lowercase()
        || !is_valid_mbx_or_bearer(bearer.expose_secret())
    {
        return Err(bad());
    }
    let key = decode_ed25519_pubkey_b64(pin).map_err(|_| bad())?;
    let path = url.path().trim_end_matches('/').to_owned();
    url.set_path(&format!("{path}/.well-known/capmail.json"));
    let discovery = http.get(url.clone()).send().await.map_err(|_| bad())?;
    if discovery.status() != reqwest::StatusCode::OK {
        return Err(bad());
    }
    let epoch = parse_optional_strict_epoch_typed(discovery.headers()).map_err(|_| bad())?;
    let bytes = read_bounded_bytes(discovery, MAX_CAPMAIL_RESPONSE_BYTES).await?;
    let doc: CapmailDiscoverySubset = serde_json::from_slice(&bytes).map_err(|_| bad())?;
    if doc.protocol != "capmail"
        || doc.protocol_epoch != CAPMAIL_PROTOCOL_EPOCH
        || epoch.is_some_and(|e| e != CAPMAIL_PROTOCOL_EPOCH)
        || !doc
            .domain
            .eq_ignore_ascii_case(mailbox.split_once('@').ok_or_else(bad)?.1)
        || key != decode_ed25519_pubkey_b64(&doc.identity_public_key).map_err(|_| bad())?
    {
        return Err(bad());
    }

    url.set_path(&format!("{path}/mcp"));
    verify_selection(http, &url, bearer, mailbox).await
}

pub(super) async fn verify_selection(
    http: &Client,
    url: &Url,
    bearer: &SecretString,
    mailbox: &str,
) -> Result<()> {
    // Muddle Box's resolve_mailbox_id rejects an omitted selector for a
    // domain-wide token, and a mismatched selector for a mailbox-bound token.
    // Neither list_folders nor list_messages echoes a mailbox address. Both
    // calls must succeed with the same bearer and pinned origin. Use folder
    // metadata to avoid reading messages or tainting the MCP token.
    for args in [json!({}), json!({"mailbox":mailbox})] {
        check_folders(http, url, bearer, mailbox, args).await?;
    }
    Ok(())
}

async fn check_folders(
    http: &Client,
    url: &Url,
    bearer: &SecretString,
    mailbox: &str,
    arguments: Value,
) -> Result<()> {
    let bad = || policy("CAPMail mailbox verification failed");
    let id = Uuid::new_v4().to_string();
    let rpc = json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{
        "name":"list_folders","arguments":arguments
    }});
    let response = http
        .post(url.clone())
        .bearer_auth(bearer.expose_secret())
        .header("accept", "application/json")
        .json(&rpc)
        .send()
        .await
        .map_err(|_| bad())?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(bad());
    }
    let bytes = read_bounded_bytes(response, MAX_CAPMAIL_RESPONSE_BYTES).await?;
    let reply: Value = serde_json::from_slice(&bytes).map_err(|_| bad())?;
    if reply["id"] != id
        || reply["jsonrpc"] != "2.0"
        || !reply["error"].is_null()
        || (!reply["result"]["isError"].is_null() && reply["result"]["isError"] != false)
    {
        return Err(bad());
    }
    let payload = decode_mcp_tool_payload(&reply).map_err(|_| bad())?;
    let folders = payload["folders"].as_array().ok_or_else(bad)?;
    if !folders.iter().any(|folder| {
        folder["name"]
            .as_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("INBOX"))
    }) || !payload["error"].is_null()
        || payload
            .get("mailbox")
            .is_some_and(|address| address != mailbox)
    {
        return Err(bad());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        extract::State,
        http::HeaderMap,
        routing::{get, post},
        Json, Router,
    };
    use std::sync::Mutex;

    const MAILBOX: &str = "user@mail.example.test";
    type Calls = Arc<Mutex<Vec<(Value, Value)>>>;

    // Model Muddle Box's resolve_mailbox_id, list_folders and JSON-RPC
    // tool_result contracts. The server source revision is linked in README.
    async fn folders(
        State(calls): State<Calls>,
        headers: HeaderMap,
        Json(msg): Json<Value>,
    ) -> Json<Value> {
        assert_eq!(headers["accept"], "application/json");
        assert_eq!(msg["jsonrpc"], "2.0");
        assert_eq!(msg["method"], "tools/call");
        assert_eq!(msg["params"]["name"], "list_folders");
        let id = &msg["id"];
        assert!(Uuid::parse_str(id.as_str().unwrap()).is_ok());
        let args = &msg["params"]["arguments"];
        calls.lock().unwrap().push((id.clone(), args.clone()));

        let token = headers["authorization"].to_str().unwrap();
        let bound = match token {
            "Bearer mbx_unbound" => None,
            "Bearer mbx_other" => Some("other@mail.example.test"),
            _ => Some(MAILBOX),
        };
        let denied = |code| {
            Json(json!({"jsonrpc":"2.0","id":id,
            "error":{"code":code,"message":"invalid mailbox selection"}}))
        };
        match (bound, args.get("mailbox")) {
            (None, None) => return denied(-32602),
            (Some(owner), Some(requested)) if requested != owner => return denied(-32003),
            _ => {}
        }
        let mut payload = json!({"folders":[{
            "name":"INBOX","role":"inbox","uidvalidity":123,"uidnext":1,
            "highest_modseq":1,"total_messages":0,"unread_messages":0
        }]});
        match token {
            "Bearer mbx_empty" => payload["folders"] = json!([]),
            "Bearer mbx_malformed" => payload["folders"] = json!({"name":"INBOX"}),
            "Bearer mbx_message" => payload = json!({"messages":[]}),
            "Bearer mbx_mismatch" => payload["mailbox"] = json!("elsewhere"),
            "Bearer mbx_revoked" if args.get("mailbox").is_some() => return denied(-32003),
            _ => {}
        }
        let mut answer = json!({"jsonrpc":"2.0","id":id,"result":{
            "content":[{"type":"text","text":payload.to_string()}],
            "structuredContent":payload
        }});
        match token {
            "Bearer mbx_wrong_id" => answer["id"] = json!("old"),
            "Bearer mbx_error" => answer["result"]["isError"] = json!(true),
            _ => {}
        }
        Json(answer)
    }

    #[tokio::test]
    async fn pin_before_bearer_and_verify_rpc_result() {
        let pin = SwarmSigningKey::generate().unwrap().public_key_b64();
        let k = pin.clone();
        let calls = Calls::default();
        let app = Router::new()
            .route(
                "/.well-known/capmail.json",
                get(move || async move {
                    Json(json!({"protocol":"capmail","protocol_epoch":1,
                    "identity_public_key":k,"domain":"mail.example.test",
                    "deliver_endpoint":"https://other.example.test/capmail/deliver"}))
                }),
            )
            .route("/mcp", post(folders))
            .with_state(calls.clone());
        let sock = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", sock.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(sock, app).await.unwrap() });
        let tok = SecretString::new("mbx_ok");
        assert!(verify_mailbox_access(&url, &pin, MAILBOX, &tok)
            .await
            .is_err());
        let http = build_http_client(true).unwrap();
        let base = validate_server_url(&url, true).unwrap();
        let other = SwarmSigningKey::generate().unwrap().public_key_b64();
        assert!(check(base.clone(), &other, MAILBOX, &tok, &http)
            .await
            .is_err());
        assert!(check(base.clone(), &pin, "user@other.test", &tok, &http)
            .await
            .is_err());
        assert!(calls.lock().unwrap().is_empty());

        check(base.clone(), &pin, MAILBOX, &tok, &http)
            .await
            .unwrap();
        {
            let seen = calls.lock().unwrap();
            assert_eq!(seen.len(), 2);
            assert_ne!(seen[0].0, seen[1].0);
            assert_eq!(seen[0].1, json!({}));
            assert_eq!(seen[1].1, json!({"mailbox":MAILBOX}));
        }

        for (token, expected_calls) in [
            ("mbx_unbound", 1),
            ("mbx_other", 2),
            ("mbx_revoked", 2),
            ("mbx_empty", 1),
            ("mbx_malformed", 1),
            ("mbx_message", 1),
            ("mbx_mismatch", 1),
            ("mbx_wrong_id", 1),
            ("mbx_error", 1),
        ] {
            calls.lock().unwrap().clear();
            assert!(check(
                base.clone(),
                &pin,
                MAILBOX,
                &SecretString::new(token),
                &http
            )
            .await
            .is_err());
            assert_eq!(calls.lock().unwrap().len(), expected_calls);
        }
        server.abort();
    }
}
