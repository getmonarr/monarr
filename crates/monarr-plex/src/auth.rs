use monarr_core::{MonarrError, Result, SecretString};
use monarr_kernel::{
    read_bounded_json, redact_error, validate_http_url_with_policy, HttpClientPool, IpScopePolicy,
};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

pub const DEFAULT_PLEX_TV_BASE: &str = "https://plex.tv";
const MAX_PLEX_AUTH_JSON_BYTES: usize = 4 * 1024 * 1024;
const PIN_CODE_CACHE_CAP: usize = 256;
const PIN_CODE_TTL: Duration = Duration::from_secs(15 * 60);

static PIN_CODES: OnceLock<Mutex<HashMap<u64, (String, Instant)>>> = OnceLock::new();

fn remember_pin_code_at(
    map: &mut HashMap<u64, (String, Instant)>,
    pin_id: u64,
    code: &str,
    now: Instant,
) {
    // Evict expired entries first so active OAuth polls are preserved.
    map.retain(|_, (_, inserted)| now.saturating_duration_since(*inserted) < PIN_CODE_TTL);
    // If still at capacity (and inserting a new pin_id), evict only the oldest entry.
    while map.len() >= PIN_CODE_CACHE_CAP && !map.contains_key(&pin_id) {
        let Some(oldest_id) = map
            .iter()
            .min_by_key(|(_, (_, inserted))| *inserted)
            .map(|(id, _)| *id)
        else {
            break;
        };
        map.remove(&oldest_id);
    }
    map.insert(pin_id, (code.to_string(), now));
}

fn remember_pin_code(pin_id: u64, code: &str) {
    let map = PIN_CODES.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    remember_pin_code_at(&mut guard, pin_id, code, Instant::now());
}

fn lookup_pin_code(pin_id: u64) -> Option<String> {
    let map = PIN_CODES.get_or_init(|| Mutex::new(HashMap::new()));
    let now = Instant::now();
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    match guard.get(&pin_id) {
        Some((code, inserted)) if now.saturating_duration_since(*inserted) < PIN_CODE_TTL => {
            Some(code.clone())
        }
        Some(_) => {
            guard.remove(&pin_id);
            None
        }
        None => None,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlexPin {
    pub id: u64,
    pub code: String,
    pub auth_url: String,
    pub expires_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PlexPinCheckResult {
    pub authenticated: bool,
    pub expires_at: Option<String>,
    #[serde(skip_serializing)]
    pub auth_token: Option<SecretString>,
    pub servers: Vec<PlexDiscoveredServer>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlexConnectionUri {
    pub uri: String,
    pub local: bool,
    pub relay: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlexDiscoveredServer {
    pub name: String,
    pub machine_id: String,
    pub product_version: Option<String>,
    pub owned: bool,
    pub recommended_url: Option<String>,
    pub connections: Vec<PlexConnectionUri>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlexUserInfo {
    pub id: u64,
    pub uuid: String,
    pub username: String,
    pub title: Option<String>,
    pub email: Option<String>,
    pub thumb: Option<String>,
    pub home: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlexSharedFriend {
    pub id: u64,
    pub uuid: Option<String>,
    pub username: String,
    pub title: Option<String>,
    pub email: Option<String>,
    pub thumb: Option<String>,
    pub home: bool,
    pub restricted: bool,
}

#[derive(Clone)]
pub struct PlexAuthClient {
    base_url: String,
    http: Client,
}

impl PlexAuthClient {
    pub fn new(base_url: Option<&str>) -> Result<Self> {
        let base = base_url
            .unwrap_or(DEFAULT_PLEX_TV_BASE)
            .trim()
            .trim_end_matches('/')
            .to_string();
        let parsed = reqwest::Url::parse(&base)
            .map_err(|e| MonarrError::Config(format!("invalid plex.tv base_url: {e}")))?;
        let is_plex_tv = base_url.is_none()
            || parsed.host_str().is_some_and(|h| {
                h.eq_ignore_ascii_case("plex.tv") || h.to_ascii_lowercase().ends_with(".plex.tv")
            });
        if is_plex_tv && !parsed.scheme().eq_ignore_ascii_case("https") {
            return Err(MonarrError::Config(
                "plex.tv authentication base_url requires https:// scheme".into(),
            ));
        }
        let scope = if is_plex_tv {
            IpScopePolicy::PublicOnly
        } else {
            IpScopePolicy::AllowPrivateButBlockMetadata
        };
        validate_http_url_with_policy(&base, scope)
            .map_err(|e| MonarrError::Config(format!("invalid plex.tv base_url: {e}")))?;
        let http = if is_plex_tv {
            HttpClientPool::shared().standard().clone()
        } else {
            HttpClientPool::shared().no_redirect_lan_safe().clone()
        };
        Ok(Self {
            base_url: base,
            http,
        })
    }

    pub async fn create_pin(&self, client_id: &str) -> Result<PlexPin> {
        let url = format!("{}/api/v2/pins?strong=true", self.base_url);
        let resp = self
            .http
            .post(&url)
            .timeout(Duration::from_secs(12))
            .header("Accept", "application/json")
            .header("X-Plex-Product", "Monarr")
            .header("X-Plex-Version", env!("CARGO_PKG_VERSION"))
            .header("X-Plex-Client-Identifier", client_id)
            .send()
            .await
            .map_err(|e| {
                MonarrError::Network(format!(
                    "plex.tv create_pin failed: {}",
                    redact_error(&e.without_url())
                ))
            })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "plex.tv create_pin HTTP {}",
                resp.status().as_u16()
            )));
        }
        let val: Value = read_bounded_json(resp, MAX_PLEX_AUTH_JSON_BYTES).await?;
        let id = val
            .get("id")
            .and_then(Value::as_u64)
            .ok_or_else(|| MonarrError::Parse("plex.tv pin response missing id".into()))?;
        let code = val
            .get("code")
            .and_then(Value::as_str)
            .ok_or_else(|| MonarrError::Parse("plex.tv pin response missing code".into()))?
            .to_string();
        let expires_at = val
            .get("expiresAt")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let auth_url = format!(
            "https://app.plex.tv/auth#?clientID={}&code={}&context%5Bdevice%5D%5Bproduct%5D=Monarr",
            percent_encoding::utf8_percent_encode(client_id, percent_encoding::NON_ALPHANUMERIC),
            percent_encoding::utf8_percent_encode(&code, percent_encoding::NON_ALPHANUMERIC),
        );
        remember_pin_code(id, &code);
        Ok(PlexPin {
            id,
            code,
            auth_url,
            expires_at,
        })
    }

    pub async fn check_pin(&self, client_id: &str, pin_id: u64) -> Result<PlexPinCheckResult> {
        let cached_code = lookup_pin_code(pin_id);
        self.check_pin_with_code(client_id, pin_id, cached_code.as_deref())
            .await
    }

    pub async fn check_pin_with_code(
        &self,
        client_id: &str,
        pin_id: u64,
        code: Option<&str>,
    ) -> Result<PlexPinCheckResult> {
        let mut url = format!("{}/api/v2/pins/{pin_id}", self.base_url);
        if let Some(c) = code.map(str::trim).filter(|s| !s.is_empty()) {
            url.push_str(&format!(
                "?code={}",
                percent_encoding::utf8_percent_encode(c, percent_encoding::NON_ALPHANUMERIC)
            ));
        }
        let resp = self
            .http
            .get(&url)
            .timeout(Duration::from_secs(12))
            .header("Accept", "application/json")
            .header("X-Plex-Product", "Monarr")
            .header("X-Plex-Client-Identifier", client_id)
            .send()
            .await
            .map_err(|e| {
                MonarrError::Network(format!(
                    "plex.tv check_pin failed: {}",
                    redact_error(&e.without_url())
                ))
            })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "plex.tv check_pin HTTP {}",
                resp.status().as_u16()
            )));
        }
        let val: Value = read_bounded_json(resp, MAX_PLEX_AUTH_JSON_BYTES).await?;
        let expires_at = val
            .get("expiresAt")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let tok = val
            .get("authToken")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| SecretString::new(s.to_string()));

        if let Some(ref secret) = tok {
            let servers = self.discover_servers(client_id, secret).await?;
            return Ok(PlexPinCheckResult {
                authenticated: true,
                expires_at,
                auth_token: tok,
                servers,
            });
        }

        Ok(PlexPinCheckResult {
            authenticated: false,
            expires_at,
            auth_token: None,
            servers: Vec::new(),
        })
    }

    pub async fn discover_servers(
        &self,
        client_id: &str,
        auth_token: &SecretString,
    ) -> Result<Vec<PlexDiscoveredServer>> {
        let url = format!(
            "{}/api/v2/resources?includeHttps=1&includeRelay=0",
            self.base_url
        );
        let resp = self
            .http
            .get(&url)
            .timeout(Duration::from_secs(12))
            .header("Accept", "application/json")
            .header("X-Plex-Product", "Monarr")
            .header("X-Plex-Client-Identifier", client_id)
            .header("X-Plex-Token", auth_token.expose_secret())
            .send()
            .await
            .map_err(|e| {
                MonarrError::Network(format!(
                    "plex.tv resources failed: {}",
                    redact_error(&e.without_url())
                ))
            })?;
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "plex.tv resources HTTP {}",
                resp.status().as_u16()
            )));
        }
        let rows: Vec<Value> = read_bounded_json(resp, MAX_PLEX_AUTH_JSON_BYTES).await?;

        let mut servers = Vec::new();
        for r in rows {
            let provides = r.get("provides").and_then(Value::as_str).unwrap_or("");
            if !provides.split(',').any(|p| p.trim() == "server") {
                continue;
            }
            let name = r
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("Plex Media Server")
                .to_string();
            let machine_id = r
                .get("clientIdentifier")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let product_version = r
                .get("productVersion")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let owned = match r.get("owned") {
                Some(Value::Bool(b)) => *b,
                Some(Value::Number(n)) => n.as_i64() == Some(1),
                Some(Value::String(s)) => {
                    let t = s.trim();
                    t == "1" || t.eq_ignore_ascii_case("true")
                }
                _ => false,
            };
            let mut connections: Vec<PlexConnectionUri> = r
                .get("connections")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|c| {
                            let uri = c.get("uri").and_then(Value::as_str)?.trim().to_string();
                            let parsed = reqwest::Url::parse(&uri).ok()?;
                            if !matches!(parsed.scheme(), "http" | "https")
                                || !parsed.username().is_empty()
                                || parsed.password().is_some()
                                || parsed.query().is_some()
                                || parsed.fragment().is_some()
                            {
                                return None;
                            }
                            if validate_http_url_with_policy(
                                &uri,
                                IpScopePolicy::AllowPrivateButBlockMetadata,
                            )
                            .is_err()
                            {
                                return None;
                            }
                            let local = c.get("local").and_then(Value::as_bool).unwrap_or(false);
                            let relay = c.get("relay").and_then(Value::as_bool).unwrap_or(false);
                            Some(PlexConnectionUri { uri, local, relay })
                        })
                        .collect()
                })
                .unwrap_or_default();

            // Prefer local non-relay connections first, always preferring HTTPS over cleartext HTTP.
            connections.sort_by_key(|c| (!c.local, c.relay, !c.uri.starts_with("https://")));
            let recommended_url = connections.first().map(|c| c.uri.clone());

            servers.push(PlexDiscoveredServer {
                name,
                machine_id,
                product_version,
                owned,
                recommended_url,
                connections,
            });
        }
        Ok(servers)
    }

    /// Fetch the authenticated Plex.tv user profile (`GET /api/v2/user`).
    pub async fn get_user(
        &self,
        client_id: &str,
        auth_token: &SecretString,
    ) -> Result<PlexUserInfo> {
        let url = format!("{}/api/v2/user", self.base_url);
        let resp = self
            .http
            .get(&url)
            .timeout(Duration::from_secs(12))
            .header("Accept", "application/json")
            .header("X-Plex-Product", "Monarr")
            .header("X-Plex-Version", env!("CARGO_PKG_VERSION"))
            .header("X-Plex-Client-Identifier", client_id)
            .header("X-Plex-Token", auth_token.expose_secret())
            .send()
            .await
            .map_err(|e| {
                MonarrError::Network(format!(
                    "plex.tv get_user failed: {}",
                    redact_error(&e.without_url())
                ))
            })?;
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
            return Err(MonarrError::Policy("plex.tv token rejected (401)".into()));
        }
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "plex.tv get_user HTTP {}",
                resp.status().as_u16()
            )));
        }
        let val: Value = read_bounded_json(resp, MAX_PLEX_AUTH_JSON_BYTES).await?;
        let id = val
            .get("id")
            .and_then(Value::as_u64)
            .ok_or_else(|| MonarrError::Parse("plex.tv user response missing id".into()))?;
        let uuid = val
            .get("uuid")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let username = val
            .get("username")
            .or_else(|| val.get("title"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("plex.tv user response missing username".into()))?
            .to_string();
        Ok(PlexUserInfo {
            id,
            uuid,
            username,
            title: val
                .get("title")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            email: val
                .get("email")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            thumb: val
                .get("thumb")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            home: val.get("home").and_then(Value::as_bool).unwrap_or(false),
        })
    }

    /// Verify that the user's Plex token has access to the configured server `machine_id`.
    pub async fn verify_server_access(
        &self,
        client_id: &str,
        auth_token: &SecretString,
        target_machine_id: &str,
    ) -> Result<bool> {
        let target = target_machine_id.trim();
        if target.is_empty() {
            return Ok(false);
        }
        let servers = self.discover_servers(client_id, auth_token).await?;
        Ok(servers
            .iter()
            .any(|s| s.machine_id.eq_ignore_ascii_case(target)))
    }

    /// List shared Plex friends (`GET /api/v2/friends`).
    pub async fn list_shared_friends(
        &self,
        client_id: &str,
        auth_token: &SecretString,
    ) -> Result<Vec<PlexSharedFriend>> {
        let url = format!("{}/api/v2/friends", self.base_url);
        let resp = self
            .http
            .get(&url)
            .timeout(Duration::from_secs(12))
            .header("Accept", "application/json")
            .header("X-Plex-Product", "Monarr")
            .header("X-Plex-Version", env!("CARGO_PKG_VERSION"))
            .header("X-Plex-Client-Identifier", client_id)
            .header("X-Plex-Token", auth_token.expose_secret())
            .send()
            .await
            .map_err(|e| {
                MonarrError::Network(format!(
                    "plex.tv friends failed: {}",
                    redact_error(&e.without_url())
                ))
            })?;
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
            return Err(MonarrError::Policy("plex.tv token rejected (401)".into()));
        }
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "plex.tv friends HTTP {}",
                resp.status().as_u16()
            )));
        }
        let rows: Vec<Value> = read_bounded_json(resp, MAX_PLEX_AUTH_JSON_BYTES).await?;
        let mut friends = Vec::with_capacity(rows.len());
        for r in rows {
            let Some(id) = r.get("id").and_then(Value::as_u64) else {
                continue;
            };
            let username = r
                .get("username")
                .or_else(|| r.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if username.is_empty() {
                continue;
            }
            friends.push(PlexSharedFriend {
                id,
                uuid: r.get("uuid").and_then(Value::as_str).map(ToOwned::to_owned),
                username,
                title: r
                    .get("title")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                email: r
                    .get("email")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                thumb: r
                    .get("thumb")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                home: r.get("home").and_then(Value::as_bool).unwrap_or(false),
                restricted: r
                    .get("restricted")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            });
        }
        Ok(friends)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::StatusCode, routing::get, Json, Router};
    use serde_json::json;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn discover_servers_prefers_https_and_check_pin_surfaces_discovery_errors() {
        let app = Router::new()
            .route(
                "/api/v2/pins/1",
                get(|| async { Json(json!({ "id": 1, "code": "ABCD", "authToken": "tok-1" })) }),
            )
            .route(
                "/api/v2/resources",
                get(|| async {
                    Json(json!([{
                        "name": "NAS",
                        "clientIdentifier": "m1",
                        "provides": "server",
                        "owned": true,
                        "connections": [
                            { "uri": "http://192.168.1.10:32400", "local": true, "relay": false },
                            { "uri": "https://192-168-1-10.plex.direct:32400", "local": true, "relay": false }
                        ]
                    }]))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let auth = PlexAuthClient::new(Some(&format!("http://{addr}"))).unwrap();
        let res = auth.check_pin("cid", 1).await.unwrap();
        assert_eq!(
            res.servers[0].recommended_url.as_deref(),
            Some("https://192-168-1-10.plex.direct:32400")
        );

        let err_app = Router::new()
            .route(
                "/api/v2/pins/2",
                get(|| async { Json(json!({ "id": 2, "code": "EFGH", "authToken": "tok-2" })) }),
            )
            .route(
                "/api/v2/resources",
                get(|| async { (StatusCode::BAD_GATEWAY, "upstream error") }),
            );
        let listener2 = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr2 = listener2.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener2, err_app).await;
        });
        let auth2 = PlexAuthClient::new(Some(&format!("http://{addr2}"))).unwrap();
        let err = auth2.check_pin("cid", 2).await.unwrap_err();
        assert!(err.to_string().contains("502"));
    }

    #[tokio::test]
    async fn get_user_verify_server_access_and_list_shared_friends() {
        let app = Router::new()
            .route(
                "/api/v2/user",
                get(|| async {
                    Json(json!({
                        "id": 77,
                        "uuid": "uuid-77",
                        "username": "alice",
                        "title": "Alice",
                        "email": "alice@example.org",
                        "home": true
                    }))
                }),
            )
            .route(
                "/api/v2/resources",
                get(|| async {
                    Json(json!([{
                        "name": "HomeNAS",
                        "clientIdentifier": "machine-xyz",
                        "provides": "server",
                        "owned": true,
                        "connections": []
                    }]))
                }),
            )
            .route(
                "/api/v2/friends",
                get(|| async {
                    Json(json!([
                        {
                            "id": 88,
                            "uuid": "uuid-88",
                            "username": "bob",
                            "title": "Bob",
                            "email": "bob@example.org",
                            "home": false,
                            "restricted": false
                        }
                    ]))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let auth = PlexAuthClient::new(Some(&format!("http://{addr}"))).unwrap();
        let tok = SecretString::new("plex-tok-123");
        let user = auth.get_user("cid", &tok).await.unwrap();
        assert_eq!(user.id, 77);
        assert_eq!(user.username, "alice");
        assert!(user.home);

        assert!(auth
            .verify_server_access("cid", &tok, "machine-xyz")
            .await
            .unwrap());
        assert!(!auth
            .verify_server_access("cid", &tok, "other-machine")
            .await
            .unwrap());

        let friends = auth.list_shared_friends("cid", &tok).await.unwrap();
        assert_eq!(friends.len(), 1);
        assert_eq!(friends[0].username, "bob");
    }

    #[tokio::test]
    async fn check_pin_redacts_pin_code_on_error_and_cache_evicts_oldest_only() {
        let sentinel_code = "PLEX_PIN_CODE_SENTINEL_7766";
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = listener.local_addr().unwrap();
        drop(listener);

        let auth = PlexAuthClient::new(Some(&format!("http://{closed_addr}"))).unwrap();
        let err = auth
            .check_pin_with_code("cid", 42, Some(sentinel_code))
            .await
            .expect_err("closed port must fail");
        assert!(
            !err.to_string().contains(sentinel_code),
            "PIN code leaked into check_pin error: {err}"
        );

        let mut map = HashMap::new();
        let t0 = Instant::now();
        for i in 0..(PIN_CODE_CACHE_CAP as u64) {
            remember_pin_code_at(&mut map, i, &format!("c{i}"), t0 + Duration::from_millis(i));
        }
        assert_eq!(map.len(), PIN_CODE_CACHE_CAP);
        // Inserting one more evicts ONLY pin 0 (the oldest), keeping pins 1..255 intact.
        remember_pin_code_at(
            &mut map,
            9999,
            "cnew",
            t0 + Duration::from_millis(PIN_CODE_CACHE_CAP as u64 + 1),
        );
        assert_eq!(map.len(), PIN_CODE_CACHE_CAP);
        assert!(!map.contains_key(&0));
        assert!(map.contains_key(&1));
        assert!(map.contains_key(&9999));
    }

    #[tokio::test]
    async fn discover_servers_defaults_owned_false_and_filters_unsafe_connections() {
        let app = Router::new().route(
            "/api/v2/resources",
            get(|| async {
                Json(json!([
                    { "name": "Missing", "clientIdentifier": "m-missing", "provides": "server", "connections": [] },
                    { "name": "BoolFalse", "clientIdentifier": "m-bfalse", "provides": "server", "owned": false, "connections": [] },
                    { "name": "IntZero", "clientIdentifier": "m-izero", "provides": "server", "owned": 0, "connections": [] },
                    { "name": "StrZero", "clientIdentifier": "m-szero", "provides": "server", "owned": "0", "connections": [] },
                    { "name": "StrFalse", "clientIdentifier": "m-sfalse", "provides": "server", "owned": "false", "connections": [] },
                    { "name": "BoolTrue", "clientIdentifier": "m-btrue", "provides": "server", "owned": true, "connections": [
                        { "uri": "http://169.254.169.254/latest/meta-data", "local": true, "relay": false },
                        { "uri": "https://user:pass@example.com:32400", "local": false, "relay": false },
                        { "uri": "https://example.com:32400?token=leak", "local": false, "relay": false },
                        { "uri": "javascript:alert(1)", "local": false, "relay": false },
                        { "uri": "https://192-168-1-5.plex.direct:32400", "local": true, "relay": false }
                    ]},
                    { "name": "IntOne", "clientIdentifier": "m-ione", "provides": "server", "owned": 1, "connections": [] },
                    { "name": "StrOne", "clientIdentifier": "m-sone", "provides": "server", "owned": "1", "connections": [] }
                ]))
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let auth = PlexAuthClient::new(Some(&format!("http://{addr}"))).unwrap();
        let tok = SecretString::new("tok-plx-01");
        let servers = auth.discover_servers("cid", &tok).await.unwrap();
        let owned_map: HashMap<&str, bool> = servers
            .iter()
            .map(|s| (s.machine_id.as_str(), s.owned))
            .collect();
        for k in ["m-missing", "m-bfalse", "m-izero", "m-szero", "m-sfalse"] {
            assert_eq!(
                owned_map.get(k),
                Some(&false),
                "{k} must default/parse false"
            );
        }
        for k in ["m-btrue", "m-ione", "m-sone"] {
            assert_eq!(owned_map.get(k), Some(&true), "{k} must parse true");
        }
        let btrue = servers.iter().find(|s| s.machine_id == "m-btrue").unwrap();
        assert_eq!(btrue.connections.len(), 1);
        assert_eq!(
            btrue.connections[0].uri,
            "https://192-168-1-5.plex.direct:32400"
        );
    }

    #[test]
    fn p2_05_plex_tv_rejects_plain_http_scheme() {
        assert!(PlexAuthClient::new(Some("http://plex.tv")).is_err());
        assert!(PlexAuthClient::new(Some("http://clients.plex.tv")).is_err());
        assert!(PlexAuthClient::new(Some("https://plex.tv")).is_ok());
    }
}
