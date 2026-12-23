use super::*;
use std::net::SocketAddr;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::{rustls, TlsAcceptor};

// Test-only trust anchor for 127.0.0.1 and localhost, optionally also ::1.
fn loopback_tls(
    ipv6: bool,
) -> (
    TlsAcceptor,
    reqwest::Certificate,
    rustls::pki_types::CertificateDer<'static>,
) {
    use ring::{
        rand::SystemRandom,
        signature::{Ed25519KeyPair, KeyPair},
    };
    use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};

    fn sequence(fields: &[&[u8]]) -> Vec<u8> {
        let data = fields.concat();
        let length = u16::try_from(data.len()).unwrap();
        let mut out = vec![0x30];
        match length {
            0..=127 => out.push(length as u8),
            128..=255 => out.extend([0x81, length as u8]),
            _ => {
                out.push(0x82);
                out.extend(length.to_be_bytes());
            }
        }
        out.extend(data);
        out
    }
    let private = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
    let key = Ed25519KeyPair::from_pkcs8(private.as_ref()).unwrap();
    let algorithm = b"\x30\x05\x06\x03\x2b\x65\x70"; // Ed25519
    let name = b"\x30\x13\x31\x11\x30\x0f\x06\x03\x55\x04\x03\x0c\x08loopback";
    let validity = b"\x30\x1e\x17\x0d200101000000Z\x17\x0d491231235959Z";
    let spki = sequence(&[algorithm, b"\x03\x21\0", key.public_key().as_ref()]);
    let mut names = b"\x87\x04\x7f\0\0\x01\x82\x09localhost".to_vec();
    if ipv6 {
        names.extend([0x87, 16]);
        names.extend(std::net::Ipv6Addr::LOCALHOST.octets());
    }
    let names = sequence(&[&names]);
    let san = sequence(&[b"\x06\x03\x55\x1d\x11\x04", &[names.len() as u8], &names]);
    let extensions = sequence(&[&san]);
    let tbs = sequence(&[
        b"\xa0\x03\x02\x01\x02\x02\x01\x01", // version 3, serial 1
        algorithm,
        name,
        validity,
        name,
        &spki,
        &[0xa3, extensions.len() as u8],
        &extensions,
    ]);
    let cert = CertificateDer::from(sequence(&[
        &tbs,
        algorithm,
        b"\x03\x41\0",
        key.sign(&tbs).as_ref(),
    ]));
    // Workspace pins ring to avoid aws-lc-rs C/assembly toolchain in static musl builds.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let server = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.clone()],
            PrivatePkcs8KeyDer::from(private.as_ref().to_vec()).into(),
        )
        .unwrap();
    (
        Arc::new(server).into(),
        reqwest::Certificate::from_der(cert.as_ref()).unwrap(),
        cert,
    )
}

async fn headers(stream: &mut (impl AsyncRead + Unpin)) -> Result<String> {
    let mut bytes = Vec::new();
    while !bytes.ends_with(b"\r\n\r\n") {
        assert!(bytes.len() < 8192);
        bytes.push(stream.read_u8().await?);
    }
    Ok(String::from_utf8(bytes).unwrap())
}

async fn expect(stream: &mut (impl AsyncRead + Unpin), bytes: &[u8]) -> Result<()> {
    let mut got = vec![0; bytes.len()];
    stream.read_exact(&mut got).await?;
    assert_eq!(got, bytes);
    Ok(())
}

#[derive(Clone, Copy, Debug)]
enum Target {
    Ipv4,
    Hostname,
    Ipv6,
    HttpsIpv6,
}

// The only possible upstream is the fixed loopback origin, never a client-supplied host.
async fn relay(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    kind: &str,
    origin: SocketAddr,
    allow: bool,
    target: Target,
) -> Result<()> {
    let [hi, lo] = origin.port().to_be_bytes();
    match kind {
        "Http" | "Https" => {
            let request = headers(&mut stream).await?;
            assert!(request.starts_with(&format!("CONNECT {origin} HTTP/1.1\r\n")));
            assert!(request
                .lines()
                .any(|h| h.eq_ignore_ascii_case(&format!("host: {origin}"))));
            assert!(!request.contains("provider-token"));
            assert!(
                request
                    .lines()
                    .any(|h| h
                        .eq_ignore_ascii_case("proxy-authorization: Basic YWxpY2U6cEBzcyMxJTJG"))
            );
            if !allow {
                stream
                    .write_all(
                        b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n",
                    )
                    .await?;
                return Ok(());
            }
            stream
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await?;
        }
        "Socks4" => {
            expect(&mut stream, &[4, 1, hi, lo, 127, 0, 0, 1, 0]).await?;
            stream
                .write_all(&[0, if allow { 90 } else { 91 }, hi, lo, 127, 0, 0, 1])
                .await?;
        }
        "Socks5" | "Socks5Proxy" => {
            let auth = if kind == "Socks5" { 2 } else { 0 };
            expect(&mut stream, &[5, 1, auth]).await?;
            stream.write_all(&[5, auth]).await?;
            if auth == 2 {
                expect(&mut stream, b"\x01\x05alice\x09p@ss#1%2F").await?;
                stream.write_all(&[1, u8::from(!allow)]).await?;
                if !allow {
                    return Ok(());
                }
            }
            let mut connect = vec![5, 1, 0];
            match target {
                Target::Ipv4 => connect.extend([1, 127, 0, 0, 1]),
                Target::Hostname => connect.extend_from_slice(b"\x03\x09localhost"),
                Target::Ipv6 | Target::HttpsIpv6 => {
                    connect.push(4);
                    connect.extend(std::net::Ipv6Addr::LOCALHOST.octets());
                }
            }
            connect.extend([hi, lo]);
            expect(&mut stream, &connect).await?;
            stream
                .write_all(&[5, if allow { 0 } else { 5 }, 0, 1, 127, 0, 0, 1, hi, lo])
                .await?;
        }
        _ => unreachable!(),
    }
    if allow {
        let mut upstream = TcpStream::connect(origin).await?;
        // Either peer can close first after the response.
        let _ = tokio::io::copy_bidirectional(&mut stream, &mut upstream).await;
    }
    Ok(())
}

fn hub_for(base: &str, proxy_url: Option<String>) -> Result<IndexerHub> {
    let hub = IndexerHub::from_configs(
        &[IndexerConfig {
            id: "tunnel".into(),
            name: "tunnel".into(),
            kind: IndexerKind::Newznab,
            url: format!("{base}/api"),
            api_key: Some(SecretString::new("provider-token")),
            burst: 32,
            proxy_url,
            ..Default::default()
        }],
        Database::open_in_memory()?,
        EventBus::default(),
    )?;
    hub.set_torznab_proxy_enabled(true);
    Ok(hub)
}

async fn tunnel_case(kind: &str, tls: &TlsAcceptor, target: Target) -> Result<()> {
    let origin = TcpListener::bind(if matches!(target, Target::Ipv6 | Target::HttpsIpv6) {
        "[::1]:0"
    } else {
        "127.0.0.1:0"
    })
    .await?;
    let addr = origin.local_addr()?;
    let base = match target {
        Target::Ipv4 | Target::HttpsIpv6 => format!("https://{addr}"),
        Target::Hostname => format!("https://localhost:{}", addr.port()),
        // Verify IPv6 literal framing independently of TLS server-name parsing.
        Target::Ipv6 => format!("http://{addr}"),
    };
    let host = if matches!(target, Target::Ipv4) {
        "127.0.0.1"
    } else {
        "[::1]"
    };
    let proxy = TcpListener::bind(format!("{host}:0")).await?;
    let host = if matches!(target, Target::HttpsIpv6) {
        "::1"
    } else {
        host
    };
    let hub = hub_for(&base, None)?;
    let vault = SecretVault::from_raw_key([21; 32]);
    let (user, password) = if matches!(kind, "Socks4" | "Socks5Proxy") {
        ("", "")
    } else {
        ("alice", "p@ss#1%2F")
    };
    let row = hub
        .indexer_resource(
            &vault,
            Kind::Proxy,
            Action::Create(json!({
                "name":"gateway","implementation":kind,"tags":[],"fields":[
                    {"name":"host","value":host},{"name":"port","value":proxy.local_addr()?.port()},
                    {"name":"username","value":user},{"name":"password","value":password}
                ]
            })),
        )
        .await?;
    assert_redacted(&row.to_string());
    let client = async {
        round_trip(&hub, "tunnel").await?;
        let stale = token(&hub, "tunnel").await?;
        let denied = token(&hub, "tunnel").await?;
        let error = hub
            .torznab_service()
            .handle_download_request("tunnel", &denied)
            .await
            .unwrap_err();
        assert_redacted(&error.to_string());
        let report = hub.search(&query("tunnel")).await;
        assert_redacted(&report.errors["tunnel"]);
        hub.indexer_resource(
            &vault,
            Kind::Proxy,
            Action::Delete(
                row["id"].as_i64().unwrap(),
                row["revision"].as_u64().unwrap(),
            ),
        )
        .await?;
        assert!(matches!(
            hub.torznab_service()
                .handle_download_request("tunnel", &stale)
                .await,
            Err(MonarrError::NotFound(_))
        ));
        Ok::<_, MonarrError>(())
    };
    let gateway = async {
        for attempt in 0..6 {
            let stream = proxy.accept().await?.0;
            if kind == "Https" {
                relay(tls.accept(stream).await?, kind, addr, attempt < 4, target).await?;
            } else {
                relay(stream, kind, addr, attempt < 4, target).await?;
            }
        }
        Ok::<_, MonarrError>(())
    };
    async fn respond(
        mut stream: impl AsyncRead + AsyncWrite + Unpin,
        base: &str,
        attempt: usize,
    ) -> Result<()> {
        let request = headers(&mut stream).await?;
        let authority = base.split_once("://").unwrap().1;
        assert!(request
            .lines()
            .any(|h| h.eq_ignore_ascii_case(&format!("host: {authority}"))));
        assert!(request.contains("apikey=provider-token"));
        assert!(!request.to_ascii_lowercase().contains("proxy-authorization"));
        assert!(
            !request.contains("alice")
                && !request.contains("p@ss")
                && !request.contains("YWxpY2U6")
        );
        let body = if attempt == 1 {
            assert!(request.starts_with("GET /download?"));
            "<nzb><file/></nzb>".to_owned()
        } else {
            assert!(request.starts_with("GET /api?"));
            format!(
                r#"<rss><channel><item><title>Example Release</title><guid>release</guid><enclosure url="{base}/download?apikey=provider-token" length="70"/></item></channel></rss>"#
            )
        };
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await?;
        stream.shutdown().await?;
        Ok(())
    }
    let provider = async {
        for attempt in 0..4 {
            let stream = origin.accept().await?.0;
            if matches!(target, Target::Ipv6) {
                respond(stream, &base, attempt).await?;
            } else {
                respond(tls.accept(stream).await?, &base, attempt).await?;
            }
        }
        Ok::<_, MonarrError>(())
    };
    tokio::try_join!(client, gateway, provider)?;
    for listener in [&proxy, &origin] {
        assert!(
            tokio::time::timeout(Duration::from_millis(10), listener.accept())
                .await
                .is_err()
        );
    }
    Ok(())
}

#[tokio::test]
async fn prowlarr_proxy_https_connect_and_socks_tunnels() -> Result<()> {
    let (tls, root, _) = loopback_tls(false);
    LOOPBACK_TLS
        .scope(root, async {
            for kind in ["Http", "Https", "Socks4", "Socks5", "Socks5Proxy"] {
                tokio::time::timeout(
                    Duration::from_secs(60),
                    tunnel_case(kind, &tls, Target::Ipv4),
                )
                .await
                .unwrap_or_else(|_| panic!("timed out on {kind}"))?;
            }
            Ok(())
        })
        .await
}

#[tokio::test]
async fn prowlarr_proxy_socks5_remote_dns_and_ipv6() -> Result<()> {
    let (tls, root, _) = loopback_tls(false);
    LOOPBACK_TLS
        .scope(root, async {
            for target in [Target::Hostname, Target::Ipv6] {
                tokio::time::timeout(Duration::from_secs(60), tunnel_case("Socks5", &tls, target))
                    .await
                    .unwrap_or_else(|_| panic!("timed out on {target:?}"))?;
            }
            Ok(())
        })
        .await
}

#[tokio::test]
async fn prowlarr_proxy_https_ipv6_literals_keep_authority_and_ip_san() -> Result<()> {
    let (tls, root, cert) = loopback_tls(true);
    LOOPBACK_TLS
        .scope(
            root,
            crate::proxy_ipv6::TEST_ROOT.scope(cert, async {
                for kind in ["Http", "Https", "Socks5", "Socks5Proxy"] {
                    tokio::time::timeout(
                        Duration::from_secs(60),
                        tunnel_case(kind, &tls, Target::HttpsIpv6),
                    )
                    .await
                    .unwrap_or_else(|_| panic!("IPv6 timeout on {kind}"))?;
                }
                Ok(())
            }),
        )
        .await
}

#[tokio::test]
async fn prowlarr_proxy_https_ipv6_refuses_wrong_san_and_unsupported_routes() -> Result<()> {
    // Trust this leaf, but only localhost and 127.0.0.1 are in its SAN.
    let (tls, root, cert) = loopback_tls(false);
    let origin = TcpListener::bind("[::1]:0").await?;
    let addr = origin.local_addr()?;
    let base = format!("https://{addr}");
    let proxy = TcpListener::bind("[::1]:0").await?;
    let endpoint = proxy.local_addr()?;
    let checks = async {
        for tls_proxy in [false, true] {
            let scheme = if tls_proxy { "https" } else { "socks5h" };
            let hub = hub_for(&base, Some(format!("{scheme}://{endpoint}")))?;
            let client = async {
                let error = hub.test_indexer("tunnel").await.unwrap_err().to_string();
                assert_redacted(&error);
                assert!(
                    error.contains(if tls_proxy {
                        "proxy CONNECT failed"
                    } else {
                        "IPv6 origin TLS verification failed"
                    }),
                    "{error}"
                );
                Ok::<_, MonarrError>(())
            };
            let gateway = async {
                let stream = proxy.accept().await?.0;
                if tls_proxy {
                    assert!(tls.accept(stream).await.is_err());
                } else {
                    relay(stream, "Socks5Proxy", addr, true, Target::HttpsIpv6).await?;
                }
                Ok::<_, MonarrError>(())
            };
            let provider = async {
                if !tls_proxy {
                    assert!(tls.accept(origin.accept().await?.0).await.is_err());
                }
                Ok::<_, MonarrError>(())
            };
            tokio::try_join!(client, gateway, provider)?;
        }
        let unsupported = hub_for(&base, Some(format!("socks4a://{endpoint}")))?;
        assert!(unsupported
            .test_indexer("tunnel")
            .await
            .unwrap_err()
            .to_string()
            .contains("SOCKS4"));
        for host in ["::ffff:169.254.169.254", "fe80::1", "::1%zone", "[::1]:123"] {
            let row = json!({"name":"invalid","implementation":"Http","fields":[
                 {"name":"host","value":host},{"name":"port","value":endpoint.port()}
            ]});
            let vault = SecretVault::from_raw_key([21; 32]);
            assert!(
                unsupported
                    .indexer_resource(&vault, Kind::Proxy, Action::Create(row))
                    .await
                    .is_err(),
                "{host}"
            );
        }
        for listener in [&proxy, &origin] {
            assert!(
                tokio::time::timeout(Duration::from_millis(10), listener.accept())
                    .await
                    .is_err()
            );
        }
        Ok::<_, MonarrError>(())
    };
    tokio::time::timeout(
        Duration::from_secs(60),
        LOOPBACK_TLS.scope(root, crate::proxy_ipv6::TEST_ROOT.scope(cert, checks)),
    )
    .await
    .expect("timed out on refused IPv6 tunnel")
}

#[tokio::test]
async fn prowlarr_proxy_unsupported_auth_never_goes_direct() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let vault = SecretVault::from_raw_key([42; 32]);
    let invalid =
        async {
            for endpoint in [
                format!("socks4a://alice:secret@{addr}"),
                format!("socks5://alice@{addr}"),
                format!("socks5h://alice:{}@{addr}", "%41".repeat(256)),
                "socks5://bad%25host:1080".to_owned(),
            ] {
                let hub = hub_for(&format!("https://{addr}"), Some(endpoint))?;
                assert_redacted(&hub.test_indexer("tunnel").await.unwrap_err().to_string());
                let report = hub.search(&query("tunnel")).await;
                assert_redacted(&report.errors["tunnel"]);
                let error = hub
                    .download_torrent_bytes(
                        Some("tunnel"),
                        &format!("https://{addr}/download"),
                        1024,
                    )
                    .await
                    .unwrap_err();
                assert!(error.to_string().contains("required indexer proxy"));
            }
            let hub = hub_for(&format!("https://{addr}"), None)?;
            for (kind, password) in [("Socks4", "secret"), ("Socks5", "")] {
                let error=hub.indexer_resource(&vault,Kind::Proxy,Action::Create(json!({
                "name":"invalid","implementation":kind,"fields":[
                    {"name":"host","value":"127.0.0.1"},{"name":"port","value":addr.port()},
                    {"name":"username","value":"alice"},{"name":"password","value":password}
                ]
            }))).await.unwrap_err();
                assert_redacted(&error.to_string());
            }
            assert_eq!(
                hub.indexer_resource(&vault, Kind::Proxy, Action::List)
                    .await?,
                json!([])
            );
            Ok(())
        };
    tokio::select! {
        result=invalid => result,
        _=listener.accept() => panic!("invalid proxy credentials reached the network"),
    }
}

#[tokio::test]
async fn prowlarr_proxy_missing_required_proxy_never_reaches_direct_origin() -> Result<()> {
    let origin = TcpListener::bind("127.0.0.1:0").await?;
    let origin_addr = origin.local_addr()?;
    let dead_proxy = TcpListener::bind("127.0.0.1:0").await?;
    let dead_port = dead_proxy.local_addr()?.port();
    drop(dead_proxy);

    let checks = async {
        for (scheme, endpoint) in [
            ("http", format!("http://127.0.0.1:{dead_port}")),
            ("http", "http://169.254.169.254:8080".to_owned()),
            ("http", "ftp://127.0.0.1:1080".to_owned()),
            ("http", "not-a-valid-proxy".to_owned()),
            ("https", format!("https://127.0.0.1:{dead_port}")),
        ] {
            let base = format!("{scheme}://{origin_addr}");
            let hub = hub_for(&base, Some(endpoint))?;

            let test_err = hub.test_indexer("tunnel").await.unwrap_err().to_string();
            assert_redacted(&test_err);

            let report = hub.search(&query("tunnel")).await;
            assert!(report.errors.contains_key("tunnel"));
            assert_redacted(&report.errors["tunnel"]);

            let torznab = hub
                .torznab_service()
                .handle_api_request(
                    "tunnel",
                    &crate::torznab::TorznabApiRequest {
                        t: Some("search".into()),
                        q: Some("release".into()),
                        ..Default::default()
                    },
                    "/torznab/tunnel/download",
                    None,
                )
                .await;
            assert_eq!(torznab.status_code, 502);
            assert_redacted(&torznab.body);

            let dl_err = hub
                .download_torrent_bytes(Some("tunnel"), &format!("{base}/download"), 1024)
                .await
                .unwrap_err()
                .to_string();
            assert_redacted(&dl_err);
        }
        Ok::<_, MonarrError>(())
    };

    tokio::time::timeout(Duration::from_secs(60), async {
        tokio::select! {
            result = checks => result,
            _ = origin.accept() => panic!("missing/invalid required proxy reached direct loopback origin"),
        }
    })
    .await
    .expect("timed out on missing required proxy test")
}

#[tokio::test]
async fn prowlarr_proxy_tunnel_cross_origin_redirect_strips_proxy_creds() -> Result<()> {
    let (tls, root, _) = loopback_tls(false);
    let origin_a = TcpListener::bind("127.0.0.1:0").await?;
    let addr_a = origin_a.local_addr()?;
    let base_a = format!("https://{addr_a}");

    let origin_b = TcpListener::bind("127.0.0.1:0").await?;
    let addr_b = origin_b.local_addr()?;
    let base_b = format!("https://{addr_b}");

    let proxy = TcpListener::bind("127.0.0.1:0").await?;
    let proxy_addr = proxy.local_addr()?;
    let proxy_url = format!("http://alice:p%40ss%231%252F@{proxy_addr}");

    let hub = IndexerHub::from_configs(
        &[
            IndexerConfig {
                id: "tunnel".into(),
                name: "tunnel".into(),
                kind: IndexerKind::Newznab,
                url: format!("{base_a}/api"),
                api_key: Some(SecretString::new("provider-token")),
                burst: 32,
                proxy_url: Some(proxy_url),
                ..Default::default()
            },
            IndexerConfig {
                id: "cdn-origin".into(),
                name: "cdn-origin".into(),
                kind: IndexerKind::Newznab,
                url: format!("{base_b}/api"),
                enabled: false,
                ..Default::default()
            },
        ],
        Database::open_in_memory()?,
        EventBus::default(),
    )?;
    hub.set_torznab_proxy_enabled(true);

    let client = async {
        round_trip(&hub, "tunnel").await?;
        Ok::<_, MonarrError>(())
    };

    let gateway = async {
        for target in [addr_a, addr_a, addr_b] {
            let stream = proxy.accept().await?.0;
            relay(stream, "Http", target, true, Target::Ipv4).await?;
        }
        Ok::<_, MonarrError>(())
    };

    let provider_a = async {
        for attempt in 0..2 {
            let mut stream = tls.accept(origin_a.accept().await?.0).await?;
            let req = headers(&mut stream).await?;
            assert!(!req.to_ascii_lowercase().contains("proxy-authorization"));
            assert!(req.contains("apikey=provider-token"));
            let response = if attempt == 0 {
                assert!(req.starts_with("GET /api?"));
                let body = format!(
                    r#"<rss><channel><item><title>Example Release</title><guid>release</guid><enclosure url="{base_a}/redirect?apikey=provider-token" length="70"/></item></channel></rss>"#
                );
                format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
            } else {
                assert!(req.starts_with("GET /redirect?"));
                format!(
                    "HTTP/1.1 302 Found\r\nLocation: {base_b}/download\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
            };
            stream.write_all(response.as_bytes()).await?;
            stream.shutdown().await?;
        }
        Ok::<_, MonarrError>(())
    };

    let provider_b = async {
        let mut stream = tls.accept(origin_b.accept().await?.0).await?;
        let req = headers(&mut stream).await?;
        assert!(req.starts_with("GET /download "));
        assert!(!req.to_ascii_lowercase().contains("proxy-authorization"));
        assert!(
            !req.contains("alice")
                && !req.contains("p@ss")
                && !req.contains("YWxpY2U6")
                && !req.contains("provider-token")
        );
        let body = "<nzb><file/></nzb>";
        stream
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await?;
        stream.shutdown().await?;
        Ok::<_, MonarrError>(())
    };

    let checks = async {
        tokio::try_join!(client, gateway, provider_a, provider_b)?;
        for listener in [&proxy, &origin_a, &origin_b] {
            assert!(
                tokio::time::timeout(Duration::from_millis(10), listener.accept())
                    .await
                    .is_err()
            );
        }
        Ok::<_, MonarrError>(())
    };

    tokio::time::timeout(
        Duration::from_secs(60),
        LOOPBACK_TLS.scope(
            root,
            crate::download::TEST_CROSS_ORIGIN_TARGETS
                .scope(vec![("127.0.0.1".into(), addr_b.port())], checks),
        ),
    )
    .await
    .expect("timed out on cross-origin CONNECT tunnel test")
}
