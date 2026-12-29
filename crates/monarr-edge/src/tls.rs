use crate::error::{EdgeError, Result};
use crate::filter::{empty_body, full_body, BoxBody};
use crate::router::{
    is_local_or_private_ip, is_normalized_host_allowed, normalize_allowed_hosts,
    validate_and_normalize_host,
};
use http::{header, HeaderValue, Method, Request, Response, StatusCode};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use monarr_core::EdgeTlsConfig;
#[allow(deprecated)] // rustls 0.23 ring provider constructor
use rustls::crypto::ring::default_provider;
use rustls::crypto::ring::sign::any_supported_type;
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::ServerConfig;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

const MAX_REDIRECT_CONNECTIONS: usize = 512;
const ACME_CHALLENGE_PREFIX: &str = "/.well-known/acme-challenge/";

type FileFingerprint = (SystemTime, u64);

/// Thread-safe certificate resolver supporting atomic zero-downtime PEM hot-reload.
pub struct HotReloadCertResolver {
    current: RwLock<Arc<CertifiedKey>>,
}

impl std::fmt::Debug for HotReloadCertResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HotReloadCertResolver")
            .finish_non_exhaustive()
    }
}

impl HotReloadCertResolver {
    pub fn from_pem_files(cert_path: &Path, key_path: &Path) -> Result<Arc<Self>> {
        let certified = load_certified_key(cert_path, key_path)?;
        Ok(Arc::new(Self {
            current: RwLock::new(Arc::new(certified)),
        }))
    }

    pub fn reload_from_pem_files(&self, cert_path: &Path, key_path: &Path) -> Result<()> {
        let certified = load_certified_key(cert_path, key_path)?;
        let mut guard = self.current.write().unwrap_or_else(|e| e.into_inner());
        *guard = Arc::new(certified);
        Ok(())
    }

    pub fn current_key(&self) -> Arc<CertifiedKey> {
        self.current
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl ResolvesServerCert for HotReloadCertResolver {
    fn resolve(&self, _client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        Some(self.current_key())
    }
}

fn load_certified_key(cert_path: &Path, key_path: &Path) -> Result<CertifiedKey> {
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert_path)
        .map_err(|e| {
            EdgeError::Tls(format!(
                "failed to open TLS certificate '{}': {e}",
                cert_path.display()
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| {
            EdgeError::Tls(format!(
                "failed to parse TLS certificate PEM '{}': {e}",
                cert_path.display()
            ))
        })?;
    if certs.is_empty() {
        return Err(EdgeError::Tls(format!(
            "TLS certificate file '{}' contains no certificates",
            cert_path.display()
        )));
    }

    let key = PrivateKeyDer::from_pem_file(key_path).map_err(|e| {
        EdgeError::Tls(format!(
            "failed to read TLS private key '{}': {e}",
            key_path.display()
        ))
    })?;
    let signing_key = any_supported_type(&key).map_err(|e| {
        EdgeError::Tls(format!(
            "unsupported TLS private key in '{}': {e}",
            key_path.display()
        ))
    })?;

    let certified = CertifiedKey::new(certs, signing_key);
    certified.keys_match().map_err(|e| {
        EdgeError::Tls(format!(
            "TLS certificate '{}' does not match private key '{}': {e}",
            cert_path.display(),
            key_path.display()
        ))
    })?;
    Ok(certified)
}

fn file_fingerprint(path: &Path) -> Option<FileFingerprint> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// Validate PEM certificate/key files or ACME configuration without starting any listener.
pub fn validate_tls_files(cfg: &EdgeTlsConfig) -> Result<()> {
    if cfg.acme.enabled {
        if cfg.cert_path.is_some() || cfg.key_path.is_some() {
            return Err(EdgeError::Config(
                "[edge.tls] cannot enable both manual cert_path/key_path and [edge.tls.acme]"
                    .to_string(),
            ));
        }
        return crate::acme::validate_acme_config(&cfg.acme);
    }
    match (&cfg.cert_path, &cfg.key_path) {
        (Some(cert), Some(key)) => {
            let _ = load_certified_key(cert, key)?;
            Ok(())
        }
        (None, None) => Ok(()),
        _ => Err(EdgeError::Config(
            "both [edge.tls].cert_path and key_path must be specified".to_string(),
        )),
    }
}

/// Build a pure-Rust `rustls` + `ring` `TlsAcceptor` with HTTP/2 (`h2`) and `http/1.1` ALPN
/// backed by an existing `HotReloadCertResolver`.
pub fn build_tls_acceptor_with_resolver(
    resolver: Arc<HotReloadCertResolver>,
) -> Result<TlsAcceptor> {
    #[allow(deprecated)] // rustls 0.23 ring provider constructor
    let provider = Arc::new(default_provider());
    let mut server_cfg = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| EdgeError::Tls(format!("TLS protocol configuration failed: {e}")))?
        .with_no_client_auth()
        .with_cert_resolver(resolver);
    server_cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(server_cfg)))
}

/// Build a `TlsAcceptor` using pure-Rust `rustls` + `ring` and spawn a hot-reload watcher task.
pub fn build_tls_acceptor(
    cfg: &EdgeTlsConfig,
    cancel: CancellationToken,
) -> Result<(TlsAcceptor, Arc<HotReloadCertResolver>)> {
    let cert_path = cfg
        .cert_path
        .clone()
        .ok_or_else(|| EdgeError::Config("missing [edge.tls].cert_path".into()))?;
    let key_path = cfg
        .key_path
        .clone()
        .ok_or_else(|| EdgeError::Config("missing [edge.tls].key_path".into()))?;

    let resolver = HotReloadCertResolver::from_pem_files(&cert_path, &key_path)?;
    let acceptor = build_tls_acceptor_with_resolver(resolver.clone())?;

    let reload_secs = cfg.reload_interval_secs.max(1);
    let watcher_resolver = resolver.clone();
    let initial_cert_fp = file_fingerprint(&cert_path);
    let initial_key_fp = file_fingerprint(&key_path);
    tokio::spawn(async move {
        let mut last_cert_fp = initial_cert_fp;
        let mut last_key_fp = initial_key_fp;
        let mut ticker = tokio::time::interval(Duration::from_secs(reload_secs));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = ticker.tick() => {
                    let cert_p = cert_path.clone();
                    let key_p = key_path.clone();
                    let prev_cert = last_cert_fp;
                    let prev_key = last_key_fp;
                    let res_ref = watcher_resolver.clone();
                    let reload_res = tokio::task::spawn_blocking(
                        move || -> Result<Option<(Option<FileFingerprint>, Option<FileFingerprint>)>> {
                            let cur_cert = file_fingerprint(&cert_p);
                            let cur_key = file_fingerprint(&key_p);
                            if cur_cert != prev_cert || cur_key != prev_key {
                                res_ref.reload_from_pem_files(&cert_p, &key_p)?;
                                Ok(Some((cur_cert, cur_key)))
                            } else {
                                Ok(None)
                            }
                        },
                    )
                    .await;

                    match reload_res {
                        Ok(Ok(Some((cur_cert, cur_key)))) => {
                            last_cert_fp = cur_cert;
                            last_key_fp = cur_key;
                            info!("monarr-edge reloaded TLS certificate and key");
                        }
                        Ok(Ok(None)) => {}
                        Ok(Err(e)) => {
                            warn!(error = %e, "monarr-edge keeping previous TLS cert after reload error");
                        }
                        Err(e) => {
                            warn!(error = %e, "monarr-edge TLS reload task failed");
                        }
                    }
                }
            }
        }
    });

    Ok((acceptor, resolver))
}

/// Spawn a plain-HTTP listener serving `/_edge/healthz`, optional ACME HTTP-01 challenges,
/// and `308 Permanent Redirect` to HTTPS.
pub async fn spawn_http_redirect_server(
    bind_addr: SocketAddr,
    tls_port: u16,
    allowed_hosts: Vec<String>,
    acme_challenges: Option<Arc<crate::acme::AcmeChallengeStore>>,
    cancel: CancellationToken,
) -> Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
    let listener = TcpListener::bind(bind_addr).await?;
    let local_addr = listener.local_addr()?;
    let normalized_allowed: Arc<Vec<String>> = Arc::new(normalize_allowed_hosts(&allowed_hosts));
    let conn_semaphore = Arc::new(Semaphore::new(MAX_REDIRECT_CONNECTIONS));

    let handle = tokio::spawn(async move {
        loop {
            let permit = tokio::select! {
                _ = cancel.cancelled() => break,
                res = conn_semaphore.clone().acquire_owned() => match res {
                    Ok(p) => p,
                    Err(_) => break,
                },
            };

            let stream = tokio::select! {
                _ = cancel.cancelled() => break,
                accepted = listener.accept() => match accepted {
                    Ok((stream, _)) => stream,
                    Err(e) => {
                        drop(permit);
                        warn!(error = %e, "HTTP redirect accept error; backing off");
                        tokio::select! {
                            _ = cancel.cancelled() => break,
                            _ = tokio::time::sleep(Duration::from_millis(10)) => {}
                        }
                        continue;
                    }
                },
            };

            let allowed = normalized_allowed.clone();
            let challenges = acme_challenges.clone();
            let conn_cancel = cancel.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let allowed = allowed.clone();
                    let challenges = challenges.clone();
                    async move {
                        Ok::<Response<BoxBody>, Infallible>(handle_redirect_request(
                            req,
                            tls_port,
                            &allowed,
                            challenges.as_deref(),
                        ))
                    }
                });
                let conn = hyper::server::conn::http1::Builder::new()
                    .keep_alive(false)
                    .timer(TokioTimer::new())
                    .header_read_timeout(Duration::from_secs(10))
                    .serve_connection(io, svc);
                tokio::pin!(conn);
                tokio::select! {
                    _ = &mut conn => {}
                    _ = conn_cancel.cancelled() => {
                        conn.as_mut().graceful_shutdown();
                        let _ = conn.await;
                    }
                }
            });
        }
    });

    Ok((local_addr, handle))
}

fn bad_request(msg: &'static str) -> Response<BoxBody> {
    Response::builder()
        .status(StatusCode::BAD_REQUEST)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(full_body(msg))
        .unwrap()
}

fn is_valid_acme_challenge_token(token: &str) -> bool {
    !token.is_empty()
        && token.len() <= 256
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn build_redirect_response(
    method: &Method,
    raw_host: &str,
    path_and_query: &str,
    tls_port: u16,
    allowed_hosts: &[String],
    acme_challenges: Option<&crate::acme::AcmeChallengeStore>,
) -> Response<BoxBody> {
    if path_and_query == "/_edge/healthz" {
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CACHE_CONTROL, "no-store")
            .body(full_body(
                r#"{"status":"ok","service":"monarr-edge","role":"http_redirect"}"#,
            ))
            .unwrap();
    }

    if *method == Method::GET {
        if let Some(store) = acme_challenges {
            if let Some(token) = path_and_query.strip_prefix(ACME_CHALLENGE_PREFIX) {
                if is_valid_acme_challenge_token(token) {
                    if let Some(key_auth) = store.get(token) {
                        return Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "text/plain")
                            .header(header::CACHE_CONTROL, "no-store")
                            .body(full_body(key_auth))
                            .unwrap();
                    }
                }
            }
        }
    }

    let Some(host) = validate_and_normalize_host(raw_host) else {
        return bad_request("invalid host header");
    };
    let host_allowed = if let Ok(ip) = host.parse::<IpAddr>() {
        is_local_or_private_ip(ip) || is_normalized_host_allowed(&host, allowed_hosts)
    } else {
        is_normalized_host_allowed(&host, allowed_hosts)
    };
    if !host_allowed {
        return bad_request("invalid host header");
    }

    if !path_and_query.starts_with('/') {
        return bad_request("invalid request target");
    }

    let host_formatted = if host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    let location = if tls_port == 443 {
        format!("https://{host_formatted}{path_and_query}")
    } else {
        format!("https://{host_formatted}:{tls_port}{path_and_query}")
    };

    let Ok(location_val) = HeaderValue::from_str(&location) else {
        return bad_request("invalid redirect location");
    };

    Response::builder()
        .status(StatusCode::PERMANENT_REDIRECT)
        .header(header::LOCATION, location_val)
        .header(header::CACHE_CONTROL, "no-store")
        .body(empty_body())
        .unwrap()
}

fn handle_redirect_request(
    req: Request<Incoming>,
    tls_port: u16,
    allowed_hosts: &[String],
    acme_challenges: Option<&crate::acme::AcmeChallengeStore>,
) -> Response<BoxBody> {
    let raw_host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    build_redirect_response(
        req.method(),
        raw_host,
        path_and_query,
        tls_port,
        allowed_hosts,
        acme_challenges,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirect_blocks_open_redirect_public_ip_and_non_slash_targets() {
        let allowed =
            normalize_allowed_hosts(&["monarr.example.com".to_string(), "*.home.arpa".to_string()]);

        // Open-redirect host smuggling attempts must return 400
        for bad_host in [
            "evil.com/x.local",
            "evil.com?x.local",
            "evil.com\\x.local",
            "[localhost]evil.com",
            "localhost:badport",
            "203.0.113.66",
            "169.254.169.254",
            "",
        ] {
            let resp =
                build_redirect_response(&Method::GET, bad_host, "/app", 8443, &allowed, None);
            assert_eq!(
                resp.status(),
                StatusCode::BAD_REQUEST,
                "expected 400 for host '{bad_host}'"
            );
            assert!(resp.headers().get(header::LOCATION).is_none());
        }

        // Non-slash path_and_query (e.g. OPTIONS *) -> 400
        let resp_star =
            build_redirect_response(&Method::OPTIONS, "localhost", "*", 8443, &allowed, None);
        assert_eq!(resp_star.status(), StatusCode::BAD_REQUEST);

        // Unrepresentable Location header (control bytes in path) -> 400 (never Location-less 308)
        let resp_ctrl =
            build_redirect_response(&Method::GET, "localhost", "/bad\r\n", 8443, &allowed, None);
        assert_eq!(resp_ctrl.status(), StatusCode::BAD_REQUEST);

        // Valid hosts redirect with 308 and Location
        let resp_ok = build_redirect_response(
            &Method::GET,
            "monarr.example.com:80",
            "/watch?id=1",
            443,
            &allowed,
            None,
        );
        assert_eq!(resp_ok.status(), StatusCode::PERMANENT_REDIRECT);
        assert_eq!(
            resp_ok.headers().get(header::LOCATION).unwrap(),
            "https://monarr.example.com/watch?id=1"
        );

        let resp_v6 = build_redirect_response(
            &Method::GET,
            "[fd12::1]:8080",
            "/live",
            8443,
            &allowed,
            None,
        );
        assert_eq!(resp_v6.status(), StatusCode::PERMANENT_REDIRECT);
        assert_eq!(
            resp_v6.headers().get(header::LOCATION).unwrap(),
            "https://[fd12::1]:8443/live"
        );
    }

    #[test]
    fn redirect_serves_acme_http01_before_308_and_validates_tokens() {
        let allowed = normalize_allowed_hosts(&["monarr.example.com".to_string()]);
        let store = crate::acme::AcmeChallengeStore::new();
        store.insert(
            "Tok_123-abc".to_string(),
            "Tok_123-abc.thumbprint".to_string(),
        );

        let resp = build_redirect_response(
            &Method::GET,
            "monarr.example.com",
            "/.well-known/acme-challenge/Tok_123-abc",
            443,
            &allowed,
            Some(&store),
        );
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            "text/plain"
        );
        assert_eq!(
            resp.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );

        // Non-GET does not answer ACME challenge
        let resp_post = build_redirect_response(
            &Method::POST,
            "monarr.example.com",
            "/.well-known/acme-challenge/Tok_123-abc",
            443,
            &allowed,
            Some(&store),
        );
        assert_eq!(resp_post.status(), StatusCode::PERMANENT_REDIRECT);

        // Unknown token falls through to 308
        let resp_unknown = build_redirect_response(
            &Method::GET,
            "monarr.example.com",
            "/.well-known/acme-challenge/unknown_token",
            443,
            &allowed,
            Some(&store),
        );
        assert_eq!(resp_unknown.status(), StatusCode::PERMANENT_REDIRECT);

        // Invalid token chars (path traversal / dot) never match store
        assert!(!is_valid_acme_challenge_token("bad..token"));
        assert!(!is_valid_acme_challenge_token("bad/token"));
        assert!(!is_valid_acme_challenge_token(""));
    }

    #[test]
    fn load_certified_key_rejects_mismatched_cert_and_key() {
        let tmp = tempfile::tempdir().unwrap();
        let gen = |cert: &Path, key: &Path| {
            let raw_key = key.with_extension("raw.pem");
            let k = std::process::Command::new("openssl")
                .args([
                    "ecparam",
                    "-name",
                    "prime256v1",
                    "-genkey",
                    "-noout",
                    "-out",
                ])
                .arg(&raw_key)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            if !k.is_ok_and(|s| s.success()) {
                return false;
            }
            let p = std::process::Command::new("openssl")
                .args(["pkcs8", "-topk8", "-nocrypt", "-in"])
                .arg(&raw_key)
                .arg("-out")
                .arg(key)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            if !p.is_ok_and(|s| s.success()) {
                return false;
            }
            let c = std::process::Command::new("openssl")
                .args(["req", "-x509", "-new", "-days", "1", "-key"])
                .arg(key)
                .arg("-out")
                .arg(cert)
                .args([
                    "-subj",
                    "/CN=localhost",
                    "-addext",
                    "subjectAltName=DNS:localhost,IP:127.0.0.1",
                ])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
            c.is_ok_and(|s| s.success())
        };

        let cert1 = tmp.path().join("cert1.pem");
        let key1 = tmp.path().join("key1.pem");
        let cert2 = tmp.path().join("cert2.pem");
        let key2 = tmp.path().join("key2.pem");
        if !gen(&cert1, &key1) || !gen(&cert2, &key2) {
            return;
        }

        assert!(load_certified_key(&cert1, &key1).is_ok());
        assert!(load_certified_key(&cert1, &key2).is_err());

        let resolver = HotReloadCertResolver::from_pem_files(&cert1, &key1).unwrap();
        let orig = resolver.current_key().cert[0].as_ref().to_vec();
        assert!(resolver.reload_from_pem_files(&cert1, &key2).is_err());
        assert_eq!(resolver.current_key().cert[0].as_ref(), orig.as_slice());
    }
}
