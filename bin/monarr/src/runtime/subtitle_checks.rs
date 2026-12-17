use super::{json, MonarrRuntime, Result, Value};
#[cfg(feature = "media-subtitles")]
use monarr_postprocess::{OpenSubtitlesV1Provider, ProviderError, SubdlProvider, SubtitleProvider};

impl MonarrRuntime {
    #[cfg(not(feature = "media-subtitles"))]
    pub(super) async fn verify_subtitle_credential(&self, _key: &str) -> Result<Value> {
        Ok(
            json!({"ok": false, "supported": false, "error": "Subtitle support is disabled in this build."}),
        )
    }

    #[cfg(feature = "media-subtitles")]
    pub(super) async fn verify_subtitle_credential(&self, key: &str) -> Result<Value> {
        let login = match key {
            "media.subdl_api_key" => {
                let Some(api_key) = self.open_vault_secret_opt(key).await? else {
                    return Ok(json!({"ok": false, "error": "Save a SubDL API key first."}));
                };
                let provider = SubdlProvider::new(self.http_pool.clone())
                    .with_api_key(Some(api_key.expose_secret().to_owned()));
                return Ok(probe(Check::Subdl(&provider)).await);
            }
            "media.opensubtitles_api_key" => false,
            "media.opensubtitles_username" | "media.opensubtitles_password" => true,
            _ => {
                return Ok(
                    json!({"ok": false, "supported": false, "error": "Unknown subtitle credential."}),
                )
            }
        };

        let slot = "media.opensubtitles_api_key";
        let api_key = match self.open_vault_secret_opt(slot).await? {
            Some(key) => Some(key.expose_secret().to_owned()),
            None => super::runtime_secret_fallback(&*self.config.read().await, slot),
        };
        if api_key.is_none() {
            return Ok(json!({"ok": false, "error": "Save an OpenSubtitles API key first."}));
        }

        // A fresh provider bypasses cached logins. An incomplete or invalid
        // optional account must never prevent the independent key test.
        let (username, password) = if login {
            let Some(user) = self
                .open_vault_secret_opt("media.opensubtitles_username")
                .await?
            else {
                return Ok(
                    json!({"ok": false, "error": "Add the OpenSubtitles username to test account login."}),
                );
            };
            let Some(pass) = self
                .open_vault_secret_opt("media.opensubtitles_password")
                .await?
            else {
                return Ok(
                    json!({"ok": false, "error": "Add the OpenSubtitles password to test account login."}),
                );
            };
            (
                Some(user.expose_secret().to_owned()),
                Some(pass.expose_secret().to_owned()),
            )
        } else {
            (None, None)
        };
        let provider = OpenSubtitlesV1Provider::new(self.db.clone(), self.http_pool.clone())
            .with_credentials(api_key, username, password);
        let check = if login {
            Check::Account(&provider)
        } else {
            Check::ApiKey(&provider)
        };
        Ok(probe(check).await)
    }
}

#[cfg(feature = "media-subtitles")]
#[derive(Clone, Copy)]
enum Check<'a> {
    ApiKey(&'a OpenSubtitlesV1Provider),
    Account(&'a OpenSubtitlesV1Provider),
    Subdl(&'a SubdlProvider),
}

#[cfg(feature = "media-subtitles")]
async fn probe(check: Check<'_>) -> Value {
    // Never forward a provider error, response body or URL. SubDL uses a
    // query-string credential and OpenSubtitles login returns a bearer token.
    let check_once = async {
        match check {
            Check::Account(provider) => {
                let account = provider.test_account().await?;
                Ok(json!({
                    "ok": true,
                    "message": "OpenSubtitles accepted the login. Restart background workers after account changes.",
                    "account_vip": account.vip,
                    "allowed_downloads": account.allowed_downloads,
                }))
            }
            Check::ApiKey(provider) => {
                let consumer_vip = provider.test_api_key().await?;
                Ok(json!({
                    "ok": true,
                    "message": "OpenSubtitles accepted the API key for searches.",
                    "consumer_vip": consumer_vip,
                }))
            }
            Check::Subdl(provider) => {
                if !provider.test_connection().await?.ok {
                    return Err(ProviderError::AuthFailed("SubDL rejected the key".into()));
                }
                Ok(json!({
                    "ok": true,
                    "message": "SubDL accepted the key. Restart background workers after key changes.",
                }))
            }
        }
    };
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), check_once).await;
    let error = match result {
        Ok(Ok(verified)) => return verified,
        Ok(Err(ProviderError::AuthFailed(_))) if matches!(check, Check::Account(_)) => {
            "Login rejected. Test the API key, then check the username and password."
        }
        Ok(Err(ProviderError::AuthFailed(_))) => "Access denied. Check the provider API key.",
        Ok(Err(ProviderError::RateLimited { .. })) => {
            "Provider rate limit reached. Try again later."
        }
        Ok(Err(ProviderError::Network(_))) => {
            "Could not reach the provider. Check connectivity and retry."
        }
        Err(_) => "The provider timed out. Try again later.",
        _ => "The provider could not confirm this credential. Check the saved value and retry.",
    };
    json!({"ok": false, "error": error})
}

#[cfg(all(test, feature = "media-subtitles"))]
#[tokio::test]
async fn vault_subtitle_checks_require_provider_evidence_and_hide_responses() {
    use super::{Database, HttpClientPool};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        for (path, status, extra, body) in [
            (
                "GET /subtitles?",
                "200 OK",
                "X-Vip-Consumer: true\r\n",
                r#"{"data":[]}"#,
            ),
            (
                "GET /subtitles?",
                "200 OK",
                "X-Vip-Consumer: false\r\nX-Vip: true\r\n",
                r#"{"data":[]}"#,
            ),
            (
                "GET /subtitles?",
                "200 OK",
                "X-Vip-User: true\r\nX-Vip: true\r\n",
                r#"{"data":[],"user":{"vip":true}}"#,
            ),
            (
                "GET /subtitles?",
                "200 OK",
                "X-Vip-Consumer: 1\r\n",
                r#"{"data":[]}"#,
            ),
            (
                "GET /subtitles?",
                "401 Unauthorized",
                "X-Vip-Consumer: true\r\n",
                r#"{"error":"fixture-secret"}"#,
            ),
            (
                "GET /subtitles?",
                "200 OK",
                "X-Vip-Consumer: true\r\n",
                r#"{"message":"fixture-secret"}"#,
            ),
            (
                "POST /login ",
                "200 OK",
                "",
                r#"{"token":"","user":{"vip":true}}"#,
            ),
            (
                "POST /login ",
                "200 OK",
                "",
                r#"{"token":"fixture-secret","user":{"vip":true,"allowed_downloads":1000,"name":"private-user","id":123}}"#,
            ),
            (
                "POST /login ",
                "200 OK",
                "X-Vip-Consumer: true\r\n",
                r#"{"token":"fixture-secret","user":{"vip":false,"allowed_downloads":0}}"#,
            ),
            (
                "POST /login ",
                "200 OK",
                "",
                r#"{"token":"fixture-secret"}"#,
            ),
            (
                "POST /login ",
                "200 OK",
                "",
                r#"{"token":"fixture-secret","base_url":"vip-api.opensubtitles.com","user":{"vip":"true","level":"VIP","allowed_downloads":-1}}"#,
            ),
            (
                "POST /login ",
                "200 OK",
                "",
                r#"{"token":"fixture-secret","user":{"allowed_downloads":1000}}"#,
            ),
            (
                "GET /subtitles?api_key=fixture-secret",
                "200 OK",
                "",
                r#"{"status":false,"subtitles":[]}"#,
            ),
            (
                "GET /subtitles?api_key=fixture-secret",
                "200 OK",
                "",
                r#"{"status":true,"subtitles":[]}"#,
            ),
        ] {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = BufReader::new(socket);
            let mut request = String::new();
            while !request.ends_with("\r\n\r\n") {
                assert!(socket.read_line(&mut request).await.unwrap() > 0);
            }
            assert!(request.starts_with(path));
            let headers = request.to_ascii_lowercase();
            if !path.contains("api_key=") {
                assert!(headers.contains("api-key: fixture-secret"));
            }
            if path.starts_with("POST") {
                let count = headers
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .unwrap();
                let mut payload = vec![0u8; count.parse().unwrap()];
                socket.read_exact(&mut payload).await.unwrap();
                assert_eq!(
                    serde_json::from_slice::<Value>(&payload).unwrap(),
                    json!({"username": "user", "password": "pass"})
                );
            }
            let reply = format!("HTTP/1.1 {status}\r\n{extra}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            socket.get_mut().write_all(reply.as_bytes()).await.unwrap();
        }
    });
    let db = Database::open_in_memory().unwrap();
    let pool = HttpClientPool::new().unwrap();
    let api_key = Some("fixture-secret".to_owned());
    let os = OpenSubtitlesV1Provider::new(db.clone(), pool.clone())
        .with_base_url(&base, true)
        .with_credentials(api_key.clone(), None, None);
    let login = OpenSubtitlesV1Provider::new(db.clone(), pool.clone())
        .with_base_url(&base, true)
        .with_credentials(api_key.clone(), Some("user".into()), Some("pass".into()));
    let subdl = SubdlProvider::new(pool)
        .with_base_urls(&base, &base, true)
        .with_api_key(api_key);
    let key = Check::ApiKey(&os);
    let account = Check::Account(&login);
    let subdl = Check::Subdl(&subdl);
    let checks = [
        (key, true, json!({"consumer_vip": true})),
        (key, true, json!({"consumer_vip": false})),
        (key, true, json!({"consumer_vip": null})),
        (key, true, json!({"consumer_vip": null})),
        (key, false, json!({})),
        (key, false, json!({})),
        (account, false, json!({})),
        (
            account,
            true,
            json!({"account_vip": true, "allowed_downloads": 1000}),
        ),
        (
            account,
            true,
            json!({"account_vip": false, "allowed_downloads": 0}),
        ),
        (
            account,
            true,
            json!({"account_vip": null, "allowed_downloads": null}),
        ),
        (
            account,
            true,
            json!({"account_vip": null, "allowed_downloads": null}),
        ),
        (
            account,
            true,
            json!({"account_vip": null, "allowed_downloads": 1000}),
        ),
        (subdl, false, json!({})),
        (subdl, true, json!({})),
    ];
    for (check, expected, evidence) in checks {
        let mut result = probe(check).await;
        assert_eq!(result["ok"], expected);
        assert!(!result.to_string().contains("fixture-secret"));
        assert!(!result.to_string().contains("private-user"));
        let fields = result.as_object_mut().unwrap();
        fields.remove("ok");
        assert!(fields
            .remove(if expected { "message" } else { "error" })
            .is_some());
        assert_eq!(result, evidence);
    }
    server.await.unwrap();
    assert!(
        monarr_postprocess::providers::list_subtitle_provider_states(&db)
            .await
            .unwrap()
            .is_empty()
    );
}
