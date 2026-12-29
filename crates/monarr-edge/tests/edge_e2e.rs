use axum::body::Body;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use axum::{Json, Router};
use bytes::Bytes;
use chrono::{Duration as ChronoDuration, Utc};
use http_body_util::{BodyExt, Empty};
use hyper_util::rt::TokioIo;
use monarr_capmail::{
    attenuate_capability, encode_cap_token, mint_capability, ControlAttenuation,
    ControlCapabilityClaims, DaemonEd25519Key,
};
use monarr_core::{
    EdgeAcmeConfig, EdgeAuthMode, EdgeAuthRule, EdgeCacheConfig, EdgeCapmailAuthConfig, EdgeConfig,
    EdgeHealthConfig, EdgeRateLimitConfig, EdgeTimeoutsConfig, EdgeTlsConfig, EdgeUpstreamRoute,
    MonarrConfig,
};
use monarr_edge::{
    check_edge_config, start_edge_server, start_edge_server_with_filters, validate_acme_config,
    EdgeCtx, EdgeFilter, FilterAction, HotReloadCertResolver, UpstreamHealth,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, RootCertStore};
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_rustls::TlsConnector;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
struct MockUpstream {
    draining: Arc<AtomicBool>,
    asset_hits: Arc<AtomicUsize>,
    slow_asset_hits: Arc<AtomicUsize>,
    vary_star_hits: Arc<AtomicUsize>,
    vary_origin_hits: Arc<AtomicUsize>,
    multi_cc_hits: Arc<AtomicUsize>,
    etag_hits: Arc<AtomicUsize>,
    zero_byte_hits: Arc<AtomicUsize>,
    stream_gate: Arc<tokio::sync::Notify>,
}

async fn spawn_mock_monarr() -> (SocketAddr, MockUpstream) {
    let state = MockUpstream {
        draining: Arc::new(AtomicBool::new(false)),
        asset_hits: Arc::new(AtomicUsize::new(0)),
        slow_asset_hits: Arc::new(AtomicUsize::new(0)),
        vary_star_hits: Arc::new(AtomicUsize::new(0)),
        vary_origin_hits: Arc::new(AtomicUsize::new(0)),
        multi_cc_hits: Arc::new(AtomicUsize::new(0)),
        etag_hits: Arc::new(AtomicUsize::new(0)),
        zero_byte_hits: Arc::new(AtomicUsize::new(0)),
        stream_gate: Arc::new(tokio::sync::Notify::new()),
    };

    let app = Router::new()
        .route("/livez", get(|| async { "ok" }))
        .route(
            "/readyz",
            get(|State(st): State<MockUpstream>| async move {
                if st.draining.load(Ordering::SeqCst) {
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({ "status": "draining", "service": "monarr" })),
                    )
                        .into_response()
                } else {
                    (
                        StatusCode::OK,
                        Json(json!({ "status": "ok", "service": "monarr" })),
                    )
                        .into_response()
                }
            }),
        )
        .route(
            "/echo-headers",
            any(|headers: HeaderMap| async move {
                let mut map = serde_json::Map::new();
                for (k, v) in headers.iter() {
                    if let Ok(s) = v.to_str() {
                        map.insert(k.as_str().to_string(), Value::String(s.to_string()));
                    }
                }
                Json(Value::Object(map))
            }),
        )
        .route(
            "/assets/app.js",
            get(
                |State(st): State<MockUpstream>, headers: HeaderMap| async move {
                    let count = st.asset_hits.fetch_add(1, Ordering::SeqCst) + 1;
                    let enc = headers
                        .get(header::ACCEPT_ENCODING)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    let body = if enc.contains("gzip") {
                        format!("gz-asset-{count}")
                    } else {
                        format!("plain-asset-{count}")
                    };
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "application/javascript")
                        .header(header::CACHE_CONTROL, "public, max-age=120")
                        .header(header::VARY, "Accept-Encoding")
                        .body(Body::from(body))
                        .unwrap()
                },
            ),
        )
        .route(
            "/assets/vary-star.js",
            get(|State(st): State<MockUpstream>| async move {
                let count = st.vary_star_hits.fetch_add(1, Ordering::SeqCst) + 1;
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/javascript")
                    .header(header::CACHE_CONTROL, "public, max-age=120")
                    .header(header::VARY, "*")
                    .body(Body::from(format!("star-{count}")))
                    .unwrap()
            }),
        )
        .route(
            "/assets/vary-origin.js",
            get(|State(st): State<MockUpstream>| async move {
                let count = st.vary_origin_hits.fetch_add(1, Ordering::SeqCst) + 1;
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/javascript")
                    .header(header::CACHE_CONTROL, "public, max-age=120")
                    .header(header::VARY, "Accept-Encoding, Origin")
                    .body(Body::from(format!("origin-{count}")))
                    .unwrap()
            }),
        )
        .route(
            "/assets/multi-cc.js",
            get(|State(st): State<MockUpstream>| async move {
                let count = st.multi_cc_hits.fetch_add(1, Ordering::SeqCst) + 1;
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/javascript")
                    .header(header::CACHE_CONTROL, "public, max-age=120")
                    .header(header::CACHE_CONTROL, "private")
                    .body(Body::from(format!("private-{count}")))
                    .unwrap()
            }),
        )
        .route(
            "/assets/etag.js",
            get(|State(st): State<MockUpstream>| async move {
                let count = st.etag_hits.fetch_add(1, Ordering::SeqCst) + 1;
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/javascript")
                    .header(header::CACHE_CONTROL, "public, max-age=120")
                    .header(header::ETAG, "\"v1-etag\"")
                    .header(header::ACCEPT_RANGES, "bytes")
                    .header("access-control-allow-origin", "*")
                    .body(Body::from(format!("etag-body-{count}")))
                    .unwrap()
            }),
        )
        .route(
            "/assets/empty/{id}",
            get(|State(st): State<MockUpstream>| async move {
                st.zero_byte_hits.fetch_add(1, Ordering::SeqCst);
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "text/plain")
                    .header(header::CACHE_CONTROL, "public, max-age=120")
                    .body(Body::empty())
                    .unwrap()
            }),
        )
        .route(
            "/assets/big-chunked.js",
            get(|| async move {
                let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(4);
                tokio::spawn(async move {
                    let _ = tx.send(Ok(Bytes::from(vec![b'a'; 128]))).await;
                    let _ = tx.send(Ok(Bytes::from(vec![b'b'; 128]))).await;
                });
                let body = Body::new(ChannelBody(rx));
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/javascript")
                    .header(header::CACHE_CONTROL, "public, max-age=120")
                    .body(body)
                    .unwrap()
            }),
        )
        .route(
            "/assets/slow-coalesce.js",
            get(|State(st): State<MockUpstream>| async move {
                let count = st.slow_asset_hits.fetch_add(1, Ordering::SeqCst) + 1;
                tokio::time::sleep(Duration::from_millis(150)).await;
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "application/javascript")
                    .header(header::CACHE_CONTROL, "public, max-age=120")
                    .body(Body::from(format!("coalesced-{count}")))
                    .unwrap()
            }),
        )
        .route(
            "/media/hls/live/stalled.ts",
            get(|| async move {
                let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(4);
                tokio::spawn(async move {
                    let _ = tx.send(Ok(Bytes::from_static(b"first-chunk"))).await;
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    drop(tx);
                });
                let body = Body::new(ChannelBody(rx));
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "video/mp2t")
                    .header(header::CACHE_CONTROL, "no-store")
                    .body(body)
                    .unwrap()
            }),
        )
        .route(
            "/media/hls/live/stream.ts",
            get(|State(st): State<MockUpstream>| async move {
                let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(4);
                let gate = st.stream_gate.clone();
                tokio::spawn(async move {
                    let _ = tx.send(Ok(Bytes::from_static(b"chunk-1|"))).await;
                    gate.notified().await;
                    let _ = tx.send(Ok(Bytes::from_static(b"chunk-2"))).await;
                });
                let body = Body::new(ChannelBody(rx));
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CONTENT_TYPE, "video/mp2t")
                    .header(header::CACHE_CONTROL, "no-store")
                    .body(body)
                    .unwrap()
            }),
        )
        .route(
            "/api/v1/status",
            get(|| async {
                Response::builder()
                    .status(StatusCode::OK)
                    .header(header::CACHE_CONTROL, "public, max-age=120")
                    .body(Body::from("api-status"))
                    .unwrap()
            }),
        )
        .route(
            "/mcp",
            any(|headers: HeaderMap| async move {
                Json(json!({
                    "ok": true,
                    "subject": headers.get("x-monarr-cap-subject").and_then(|v| v.to_str().ok()),
                    "token_id": headers.get("x-monarr-cap-token-id").and_then(|v| v.to_str().ok()),
                }))
            }),
        )
        .route(
            "/ws/events",
            get(|ws: WebSocketUpgrade| async move {
                ws.on_upgrade(|mut socket: WebSocket| async move {
                    while let Some(Ok(msg)) = socket.recv().await {
                        if let Message::Text(t) = msg {
                            let _ = socket.send(Message::Text(format!("echo:{t}").into())).await;
                        }
                    }
                })
            }),
        )
        .with_state(state.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, state)
}

struct ChannelBody(mpsc::Receiver<Result<Bytes, std::io::Error>>);

impl http_body::Body for ChannelBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        match self.0.poll_recv(cx) {
            std::task::Poll::Ready(Some(Ok(bytes))) => {
                std::task::Poll::Ready(Some(Ok(http_body::Frame::data(bytes))))
            }
            std::task::Poll::Ready(Some(Err(e))) => std::task::Poll::Ready(Some(Err(e))),
            std::task::Poll::Ready(None) => std::task::Poll::Ready(None),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    }
}

fn mint_test_cap1(
    issuer: &DaemonEd25519Key,
    token_id: &str,
    parent_token_id: Option<&str>,
    scopes: &[&str],
    expires_in_secs: i64,
) -> String {
    let now = Utc::now();
    let claims = ControlCapabilityClaims {
        token_id: token_id.to_string(),
        parent_token_id: parent_token_id.map(ToOwned::to_owned),
        issuer_domain: "monarr.local".to_string(),
        subject: "edge-agent".to_string(),
        preset: None,
        allowed_tools: vec!["*".to_string()],
        allowed_http_scopes: scopes.iter().map(|s| (*s).to_string()).collect(),
        allowed_download_roots: Vec::new(),
        allow_destructive: false,
        require_remote_hitl: false,
        issued_at: now - ChronoDuration::seconds(5),
        expires_at: now + ChronoDuration::seconds(expires_in_secs),
    };
    let signed = mint_capability(issuer, claims).unwrap();
    encode_cap_token(&signed).unwrap()
}

async fn send_http_request(
    addr: SocketAddr,
    method: http::Method,
    path: &str,
    host_override: Option<&str>,
    extra_headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Bytes) {
    let stream = TcpStream::connect(addr).await.unwrap();
    let io = TokioIo::new(stream);
    let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await.unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let default_host = format!("127.0.0.1:{}", addr.port());
    let host = host_override.unwrap_or(&default_host);
    let mut req = http::Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, host);
    for (k, v) in extra_headers {
        req = req.header(*k, *v);
    }
    let resp = sender
        .send_request(req.body(Empty::<Bytes>::new()).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    (status, headers, body)
}

async fn send_http_get(
    addr: SocketAddr,
    path: &str,
    extra_headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Bytes) {
    send_http_request(addr, http::Method::GET, path, None, extra_headers).await
}

async fn send_raw_http_status(addr: SocketAddr, raw_req: &str) -> u16 {
    let mut tcp = TcpStream::connect(addr).await.unwrap();
    tcp.write_all(raw_req.as_bytes()).await.unwrap();
    let mut buf = vec![0u8; 2048];
    let n = tokio::time::timeout(Duration::from_secs(2), tcp.read(&mut buf))
        .await
        .unwrap()
        .unwrap();
    let head = String::from_utf8_lossy(&buf[..n]);
    let status_line = head.lines().next().unwrap_or("");
    status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0)
}

#[tokio::test]
async fn e2e_proxy_headers_drain_cache_streaming_ratelimit_and_multi_upstream() {
    let (primary_addr, mock) = spawn_mock_monarr().await;

    let extra_app = Router::new().route("/api/v2/app/version", get(|| async { "v5.3.1-extra" }));
    let extra_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let extra_addr = extra_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(extra_listener, extra_app).await;
    });

    let cfg = EdgeConfig {
        bind_addr: "127.0.0.1:0".into(),
        upstream_url: format!("http://{primary_addr}"),
        health: EdgeHealthConfig {
            poll_interval_secs: 1,
            unhealthy_threshold: 1,
            maintenance_retry_after_secs: 3,
            ..EdgeHealthConfig::default()
        },
        rate_limit: EdgeRateLimitConfig {
            enabled: true,
            requests_per_sec: 50,
            burst: 50,
            ..EdgeRateLimitConfig::default()
        },
        upstreams: vec![EdgeUpstreamRoute {
            name: "qbit".into(),
            path_prefix: "/qbit".into(),
            host: None,
            target_url: format!("http://{extra_addr}"),
            strip_prefix: true,
            preserve_host: false,
            health_path: None,
            unbuffered: false,
            auth_mode: None,
            required_cap1_scope: None,
        }],
        ..EdgeConfig::default()
    };

    let cancel = CancellationToken::new();
    let handle = start_edge_server(cfg, cancel.clone()).await.unwrap();
    let edge = handle.listen_addr;

    // Wait for initial /readyz probe to mark primary Healthy.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(handle.health.get("primary").await, UpstreamHealth::Healthy);

    // 1. Spoofed forwarding headers stripped & clean headers injected.
    let (status, headers, body) = send_http_get(
        edge,
        "/echo-headers",
        &[
            ("x-forwarded-for", "9.9.9.9"),
            ("cf-connecting-ip", "8.8.8.8"),
            ("x-monarr-cap-subject", "spoofed-admin"),
        ],
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.contains_key("x-request-id"));
    assert_eq!(
        headers
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    let echoed: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(echoed["x-forwarded-for"], "127.0.0.1");
    assert_eq!(echoed["x-forwarded-proto"], "http");
    assert!(echoed.get("cf-connecting-ip").is_none());
    assert!(echoed.get("x-monarr-cap-subject").is_none());

    // 2. Disallowed & malformed Hosts rejected (including evil.com/x.local & public IP).
    for bad_host in ["evil.example.org", "evil.com/x.local", "203.0.113.66"] {
        let (st, _, _) =
            send_http_request(edge, http::Method::GET, "/livez", Some(bad_host), &[]).await;
        assert_eq!(
            st,
            StatusCode::BAD_REQUEST,
            "host {bad_host} must be rejected"
        );
        let (hz_st, _, _) = send_http_request(
            edge,
            http::Method::GET,
            "/_edge/healthz",
            Some(bad_host),
            &[],
        )
        .await;
        assert_eq!(
            hz_st,
            StatusCode::BAD_REQUEST,
            "/_edge/healthz must reject disallowed host {bad_host}"
        );
    }

    // 3. Multi-upstream routing with strip_prefix.
    let (st, _, body) = send_http_get(edge, "/qbit/api/v2/app/version", &[]).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(&body[..], b"v5.3.1-extra");

    // 4. Edge cache MISS -> HIT with Vary: Accept-Encoding + Cookie BYPASS.
    let (st1, h1, b1) = send_http_get(edge, "/assets/app.js", &[("accept-encoding", "gzip")]).await;
    assert_eq!(st1, StatusCode::OK);
    assert_eq!(
        h1.get("x-edge-cache").and_then(|v| v.to_str().ok()),
        Some("MISS")
    );
    assert_eq!(&b1[..], b"gz-asset-1");

    let (st2, h2, b2) = send_http_get(edge, "/assets/app.js", &[("accept-encoding", "gzip")]).await;
    assert_eq!(st2, StatusCode::OK);
    assert_eq!(
        h2.get("x-edge-cache").and_then(|v| v.to_str().ok()),
        Some("HIT")
    );
    assert!(h2.contains_key(header::AGE));
    assert_eq!(&b2[..], b"gz-asset-1");

    let (_, h3, b3) =
        send_http_get(edge, "/assets/app.js", &[("accept-encoding", "identity")]).await;
    assert_eq!(
        h3.get("x-edge-cache").and_then(|v| v.to_str().ok()),
        Some("MISS")
    );
    assert_eq!(&b3[..], b"plain-asset-2");

    let (_, h4, _) =
        send_http_get(edge, "/assets/app.js", &[("cookie", "monarr_session=abc")]).await;
    assert_eq!(
        h4.get("x-edge-cache").and_then(|v| v.to_str().ok()),
        Some("BYPASS")
    );
    assert_eq!(mock.asset_hits.load(Ordering::SeqCst), 3);

    // 5. True zero-copy unbuffered streaming: chunk-1 arrives before chunk-2 is released.
    let stream = TcpStream::connect(edge).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let mut s_resp = sender
        .send_request(
            http::Request::builder()
                .uri("/media/hls/live/stream.ts")
                .header(header::HOST, format!("127.0.0.1:{}", edge.port()))
                .body(Empty::<Bytes>::new())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(s_resp.status(), StatusCode::OK);
    let first = tokio::time::timeout(Duration::from_secs(2), s_resp.body_mut().frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_data()
        .unwrap();
    assert_eq!(&first[..], b"chunk-1|");
    mock.stream_gate.notify_waiters();
    let rest = s_resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&rest[..], b"chunk-2");

    // 6. Drain-aware maintenance page (HTML & JSON) while /_edge/healthz and /livez stay 200.
    mock.draining.store(true, Ordering::SeqCst);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if handle.health.get("primary").await == UpstreamHealth::Draining {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "edge did not detect draining"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let (m_st, m_h, m_body) = send_http_get(edge, "/", &[("accept", "text/html")]).await;
    assert_eq!(m_st, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        m_h.get("retry-after").and_then(|v| v.to_str().ok()),
        Some("3")
    );
    assert!(String::from_utf8_lossy(&m_body).contains("Monarr is upgrading"));

    let (mj_st, _, mj_body) =
        send_http_get(edge, "/api/v1/status", &[("accept", "application/json")]).await;
    assert_eq!(mj_st, StatusCode::SERVICE_UNAVAILABLE);
    let mj: Value = serde_json::from_slice(&mj_body).unwrap();
    assert_eq!(mj["status"], "draining");

    // /_edge/healthz returns minimal sanitized JSON without leaking upstream/cache internals.
    let (eh_st, _, eh_body) = send_http_get(edge, "/_edge/healthz", &[]).await;
    assert_eq!(eh_st, StatusCode::OK);
    let eh: Value = serde_json::from_slice(&eh_body).unwrap();
    assert_eq!(eh, json!({ "status": "ok", "service": "monarr-edge" }));

    let (lz_st, _, _) = send_http_get(edge, "/livez", &[]).await;
    assert_eq!(lz_st, StatusCode::OK);

    cancel.cancel();
    let _ = handle.task.await;
}

#[tokio::test]
async fn e2e_websocket_upgrade_tunnel() {
    let (primary_addr, _mock) = spawn_mock_monarr().await;
    let cfg = EdgeConfig {
        bind_addr: "127.0.0.1:0".into(),
        upstream_url: format!("http://{primary_addr}"),
        ..EdgeConfig::default()
    };

    let cancel = CancellationToken::new();
    let handle = start_edge_server(cfg, cancel.clone()).await.unwrap();
    let edge = handle.listen_addr;
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Raw RFC 6455 handshake + single masked text frame echo.
    let mut tcp = TcpStream::connect(edge).await.unwrap();
    let req = format!(
        "GET /ws/events HTTP/1.1\r\n\
         Host: 127.0.0.1:{}\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Sec-WebSocket-Version: 13\r\n\r\n",
        edge.port()
    );
    tcp.write_all(req.as_bytes()).await.unwrap();

    let mut resp_buf = vec![0u8; 1024];
    let n = tcp.read(&mut resp_buf).await.unwrap();
    let resp_head = String::from_utf8_lossy(&resp_buf[..n]);
    assert!(
        resp_head.starts_with("HTTP/1.1 101"),
        "unexpected response: {resp_head}"
    );
    // Security headers must NOT be injected onto 101 Switching Protocols.
    let lower_head = resp_head.to_ascii_lowercase();
    assert!(!lower_head.contains("x-content-type-options:"));
    assert!(!lower_head.contains("x-edge-cache:"));

    // Send masked text frame: "hi"
    let mask = [0x12u8, 0x34, 0x56, 0x78];
    let payload = [b'h' ^ mask[0], b'i' ^ mask[1]];
    let mut frame = vec![0x81, 0x82];
    frame.extend_from_slice(&mask);
    frame.extend_from_slice(&payload);
    tcp.write_all(&frame).await.unwrap();

    let mut reply = vec![0u8; 64];
    let rn = tokio::time::timeout(Duration::from_secs(2), tcp.read(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply[0], 0x81);
    assert_eq!(reply[1], 7); // "echo:hi".len()
    assert_eq!(&reply[2..rn], b"echo:hi");

    cancel.cancel();
    let _ = handle.task.await;
}

#[tokio::test]
async fn e2e_capmail_auth_attenuation_parent_revocation_cross_plane_destructive_and_strip() {
    let (primary_addr, _mock) = spawn_mock_monarr().await;

    let qbit_app = Router::new().route(
        "/echo",
        any(|headers: HeaderMap| async move {
            let mut map = serde_json::Map::new();
            for (k, v) in headers.iter() {
                if let Ok(s) = v.to_str() {
                    map.insert(k.as_str().to_string(), Value::String(s.to_string()));
                }
            }
            Json(Value::Object(map))
        }),
    );
    let qbit_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let qbit_addr = qbit_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(qbit_listener, qbit_app).await;
    });

    let issuer = DaemonEd25519Key::generate().unwrap();
    let rev_file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(rev_file.path(), "parent-revoked\n").unwrap();

    let cfg = EdgeConfig {
        bind_addr: "127.0.0.1:0".into(),
        upstream_url: format!("http://{primary_addr}"),
        capmail_auth: EdgeCapmailAuthConfig {
            enabled: true,
            trusted_issuer_pubkeys: vec![issuer.public_key_b64()],
            trusted_issuer_domains: vec!["monarr.local".into()],
            revocation_file: Some(rev_file.path().to_path_buf()),
            revocation_reload_secs: 1,
            forward_identity_headers: true,
            strip_token_upstream: true,
            default_mode: EdgeAuthMode::Passthrough,
            route_rules: vec![EdgeAuthRule {
                path_prefix: "/mcp".into(),
                mode: EdgeAuthMode::RequireCap1,
                required_scope: Some("edge:mcp".into()),
            }],
        },
        upstreams: vec![EdgeUpstreamRoute {
            name: "qbit".into(),
            path_prefix: "/qbit".into(),
            host: None,
            target_url: format!("http://{qbit_addr}"),
            strip_prefix: true,
            preserve_host: false,
            health_path: None,
            unbuffered: false,
            auth_mode: Some(EdgeAuthMode::RequireCap1),
            required_cap1_scope: Some("edge:upstream:qbit".into()),
        }],
        ..EdgeConfig::default()
    };

    let cancel = CancellationToken::new();
    let handle = start_edge_server(cfg, cancel.clone()).await.unwrap();
    let edge = handle.listen_addr;
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Missing token on require_cap1 -> 401
    let (st, _, _) = send_http_get(edge, "/mcp", &[]).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // Path-traversal & normalization bypass attempts against /mcp must NEVER succeed.
    for variant in ["//mcp", "/./mcp", "/public/../mcp", "/%6dcp", "/MCP"] {
        let (st, _, _) = send_http_get(edge, variant, &[]).await;
        assert!(
            st == StatusCode::UNAUTHORIZED || st == StatusCode::BAD_REQUEST,
            "path variant '{variant}' bypassed auth with status {st}"
        );
    }
    // Raw TCP test for backslash path `/\mcp` (rejected as 400 Bad Request).
    let backslash_status = send_raw_http_status(
        edge,
        &format!(
            "GET /\\mcp HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
            edge.port()
        ),
    )
    .await;
    assert_eq!(backslash_status, 400);

    // Cross-plane scap1.* rejected even on passthrough route AND even when preceded by
    // a benign Authorization: Bearer x header alongside X-Api-Key: scap1.secret!
    let (st, _, _) = send_http_get(edge, "/livez", &[("authorization", "Bearer scap1.abc")]).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    let (st_combo, _, body_combo) = send_http_get(
        edge,
        "/livez",
        &[
            ("authorization", "Bearer normal-token"),
            ("x-api-key", "scap1.secret"),
        ],
    )
    .await;
    assert_eq!(st_combo, StatusCode::UNAUTHORIZED);
    assert!(String::from_utf8_lossy(&body_combo).contains("cross_plane_token_rejected"));

    // Valid attenuated token -> 200 with forwarded identity headers.
    let parent_claims = ControlCapabilityClaims {
        token_id: "parent-ok".into(),
        parent_token_id: None,
        issuer_domain: "monarr.local".into(),
        subject: "edge-agent".into(),
        preset: None,
        allowed_tools: vec!["*".into()],
        allowed_http_scopes: vec!["edge:mcp".into(), "edge:metrics".into()],
        allowed_download_roots: Vec::new(),
        allow_destructive: false,
        require_remote_hitl: false,
        issued_at: Utc::now() - ChronoDuration::seconds(5),
        expires_at: Utc::now() + ChronoDuration::seconds(300),
    };
    let parent = mint_capability(&issuer, parent_claims).unwrap();
    let narrowed = attenuate_capability(
        &issuer,
        &parent,
        ControlAttenuation {
            restrict_http_scopes: Some(vec!["edge:mcp".into()]),
            ..Default::default()
        },
    )
    .unwrap();
    let narrowed_tok = encode_cap_token(&narrowed).unwrap();
    let auth_val = format!("Bearer {narrowed_tok}");

    let (st, _, body) = send_http_get(edge, "/mcp", &[("authorization", &auth_val)]).await;
    assert_eq!(st, StatusCode::OK);
    let parsed: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(parsed["subject"], "edge-agent");
    assert_eq!(parsed["token_id"], "parent-ok");

    // Child whose parent_token_id is revoked -> 401.
    let child_tok = mint_test_cap1(
        &issuer,
        "child-1",
        Some("parent-revoked"),
        &["edge:mcp"],
        300,
    );
    let child_auth = format!("Bearer {child_tok}");
    let (st, _, body) = send_http_get(edge, "/mcp", &[("authorization", &child_auth)]).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert!(String::from_utf8_lossy(&body).contains("capability_parent_revoked"));

    // CAPMail allow_destructive = false rejects DELETE on /qbit with 403,
    // while GET succeeds with raw cap1.* Authorization stripped and Host rewritten to qbit authority.
    let qbit_tok = mint_test_cap1(&issuer, "qbit-1", None, &["edge:upstream:qbit"], 300);
    let qbit_auth = format!("Bearer {qbit_tok}");

    let (del_st, _, _) = send_http_request(
        edge,
        http::Method::DELETE,
        "/qbit/echo",
        None,
        &[("authorization", &qbit_auth)],
    )
    .await;
    assert_eq!(del_st, StatusCode::FORBIDDEN);

    let (get_st, _, qbit_body) =
        send_http_get(edge, "/qbit/echo", &[("authorization", &qbit_auth)]).await;
    assert_eq!(get_st, StatusCode::OK);
    let qbit_headers: Value = serde_json::from_slice(&qbit_body).unwrap();
    assert!(
        qbit_headers.get("authorization").is_none(),
        "raw cap1.* Authorization must be stripped before non-primary upstream"
    );
    assert_eq!(qbit_headers["host"], qbit_addr.to_string());

    cancel.cancel();
    let _ = handle.task.await;
}

#[tokio::test]
async fn e2e_cache_hardening_chunked_streaming_etag_head_and_max_entries() {
    let (primary_addr, mock) = spawn_mock_monarr().await;
    let cfg = EdgeConfig {
        bind_addr: "127.0.0.1:0".into(),
        upstream_url: format!("http://{primary_addr}"),
        cache: EdgeCacheConfig {
            enabled: true,
            max_bytes: 1024 * 1024,
            max_entry_bytes: 64,
            max_entries: 2,
            default_ttl_secs: 60,
            max_ttl_secs: 120,
            cache_hls_segments: false,
        },
        ..EdgeConfig::default()
    };

    let cancel = CancellationToken::new();
    let handle = start_edge_server(cfg, cancel.clone()).await.unwrap();
    let edge = handle.listen_addr;
    tokio::time::sleep(Duration::from_millis(100)).await;

    // 1. Chunked response > max_entry_bytes streams 200 OK cleanly (NEVER 502).
    let (st, _, body) = send_http_get(edge, "/assets/big-chunked.js", &[]).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body.len(), 256);

    // 2. Cache poisoning defenses: Vary: *, Vary: Origin, multi-header Cache-Control: private.
    for path in [
        "/assets/vary-star.js",
        "/assets/vary-origin.js",
        "/assets/multi-cc.js",
    ] {
        let (s1, h1, _) = send_http_get(edge, path, &[]).await;
        let (s2, h2, _) = send_http_get(edge, path, &[]).await;
        assert_eq!(s1, StatusCode::OK);
        assert_eq!(s2, StatusCode::OK);
        assert_eq!(
            h1.get("x-edge-cache").and_then(|v| v.to_str().ok()),
            Some("MISS")
        );
        assert_eq!(
            h2.get("x-edge-cache").and_then(|v| v.to_str().ok()),
            Some("MISS"),
            "{path} must never be served from cache"
        );
    }
    assert_eq!(mock.vary_star_hits.load(Ordering::SeqCst), 2);
    assert_eq!(mock.vary_origin_hits.load(Ordering::SeqCst), 2);
    assert_eq!(mock.multi_cc_hits.load(Ordering::SeqCst), 2);

    // 3. X-Emby-Token, ?token=secret, and path traversal onto /api/v1/status all BYPASS cache.
    let (_, h_emby, _) =
        send_http_get(edge, "/assets/etag.js", &[("x-emby-token", "emby-secret")]).await;
    assert_eq!(
        h_emby.get("x-edge-cache").and_then(|v| v.to_str().ok()),
        Some("BYPASS")
    );
    let (_, h_qs, _) = send_http_get(edge, "/assets/etag.js?token=secret", &[]).await;
    assert_eq!(
        h_qs.get("x-edge-cache").and_then(|v| v.to_str().ok()),
        Some("BYPASS")
    );
    let (_, h_trav, _) = send_http_get(edge, "/assets/../api/v1/status", &[]).await;
    assert_eq!(
        h_trav.get("x-edge-cache").and_then(|v| v.to_str().ok()),
        Some("BYPASS")
    );

    // 4. Populate cache for /assets/etag.js -> HEAD HIT preserves Content-Length -> If-None-Match returns 304.
    let (st_g, h_g, b_g) = send_http_get(edge, "/assets/etag.js", &[]).await;
    assert_eq!(st_g, StatusCode::OK);
    assert_eq!(
        h_g.get("x-edge-cache").and_then(|v| v.to_str().ok()),
        Some("MISS")
    );
    assert_eq!(
        h_g.get("access-control-allow-origin")
            .and_then(|v| v.to_str().ok()),
        Some("*")
    );

    let (st_head, h_head, b_head) =
        send_http_request(edge, http::Method::HEAD, "/assets/etag.js", None, &[]).await;
    assert_eq!(st_head, StatusCode::OK);
    assert!(b_head.is_empty());
    assert_eq!(
        h_head.get("x-edge-cache").and_then(|v| v.to_str().ok()),
        Some("HIT")
    );
    assert_eq!(
        h_head
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()),
        Some(b_g.len().to_string().as_str())
    );
    assert!(h_head.contains_key(header::AGE));

    let (st_304, h_304, b_304) =
        send_http_get(edge, "/assets/etag.js", &[("if-none-match", "\"v1-etag\"")]).await;
    assert_eq!(st_304, StatusCode::NOT_MODIFIED);
    assert!(b_304.is_empty());
    assert_eq!(
        h_304.get("x-edge-cache").and_then(|v| v.to_str().ok()),
        Some("HIT")
    );
    assert!(h_304.contains_key(header::AGE));
    assert_eq!(
        h_304.get(header::ETAG).and_then(|v| v.to_str().ok()),
        Some("\"v1-etag\"")
    );

    // 5. max_entries = 2 caps even 0-byte responses: inserting 3 entries evicts the oldest.
    let (_, _, _) = send_http_get(edge, "/assets/empty/1", &[]).await;
    let (_, _, _) = send_http_get(edge, "/assets/empty/2", &[]).await;
    let (_, _, _) = send_http_get(edge, "/assets/empty/3", &[]).await;
    let (_, h_evicted, _) = send_http_get(edge, "/assets/empty/1", &[]).await;
    assert_eq!(
        h_evicted.get("x-edge-cache").and_then(|v| v.to_str().ok()),
        Some("MISS")
    );

    cancel.cancel();
    let _ = handle.task.await;
}

#[tokio::test]
async fn e2e_trusted_downstream_proxies_and_rate_limit_isolation() {
    let (primary_addr, _mock) = spawn_mock_monarr().await;
    let cfg = EdgeConfig {
        bind_addr: "127.0.0.1:0".into(),
        upstream_url: format!("http://{primary_addr}"),
        trusted_downstream_proxies: 1,
        rate_limit: EdgeRateLimitConfig {
            enabled: true,
            requests_per_sec: 1,
            burst: 1,
            ..EdgeRateLimitConfig::default()
        },
        ..EdgeConfig::default()
    };

    let cancel = CancellationToken::new();
    let handle = start_edge_server(cfg, cancel.clone()).await.unwrap();
    let edge = handle.listen_addr;
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Loopback peer is a trusted proxy: right-to-left hop 1 resolves 198.51.100.42 and preserves XFP=https.
    let (st1, h1, body1) = send_http_get(
        edge,
        "/echo-headers",
        &[
            ("x-forwarded-for", "1.2.3.4, 198.51.100.42"),
            ("x-forwarded-proto", "https"),
        ],
    )
    .await;
    assert_eq!(st1, StatusCode::OK);
    assert!(h1.contains_key(header::STRICT_TRANSPORT_SECURITY));
    let echoed: Value = serde_json::from_slice(&body1).unwrap();
    assert_eq!(echoed["x-forwarded-for"], "198.51.100.42");
    assert_eq!(echoed["x-forwarded-proto"], "https");

    // Second request for the same client IP hits 429, while a distinct client IP succeeds.
    let (st_rl, _, _) = send_http_get(
        edge,
        "/livez",
        &[("x-forwarded-for", "9.9.9.9, 198.51.100.42")],
    )
    .await;
    assert_eq!(st_rl, StatusCode::TOO_MANY_REQUESTS);

    let (st_other, _, _) =
        send_http_get(edge, "/livez", &[("x-forwarded-for", "198.51.100.99")]).await;
    assert_eq!(st_other, StatusCode::OK);

    cancel.cancel();
    let _ = handle.task.await;
}

#[tokio::test]
async fn e2e_fast_graceful_shutdown_with_open_keepalive_and_custom_filter() {
    struct HeaderInjectFilter;

    #[async_trait::async_trait]
    impl EdgeFilter for HeaderInjectFilter {
        async fn early_request_filter(
            &self,
            _uri: &http::Uri,
            headers: &mut HeaderMap,
            _ctx: &mut EdgeCtx,
        ) -> FilterAction {
            // Confirm spoofed CAPMail identity headers were already stripped before early filter.
            assert!(!headers.contains_key("x-monarr-cap-subject"));
            FilterAction::Continue
        }

        async fn upstream_response_filter(
            &self,
            resp: &mut http::Response<monarr_edge::BoxBody>,
            _ctx: &mut EdgeCtx,
        ) {
            resp.headers_mut()
                .insert("x-custom-filter", http::HeaderValue::from_static("active"));
        }
    }

    let (primary_addr, _mock) = spawn_mock_monarr().await;
    let cfg = EdgeConfig {
        bind_addr: "127.0.0.1:0".into(),
        upstream_url: format!("http://{primary_addr}"),
        timeouts: EdgeTimeoutsConfig {
            shutdown_grace_secs: 15,
            ..EdgeTimeoutsConfig::default()
        },
        ..EdgeConfig::default()
    };

    let cancel = CancellationToken::new();
    let handle =
        start_edge_server_with_filters(cfg, vec![Arc::new(HeaderInjectFilter)], cancel.clone())
            .await
            .unwrap();
    let edge = handle.listen_addr;
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Keep an HTTP/1.1 keep-alive connection open and idle.
    let stream = TcpStream::connect(edge).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    let _conn_task = tokio::spawn(async move {
        let _ = conn.await;
    });
    let resp = sender
        .send_request(
            http::Request::builder()
                .uri("/livez")
                .header(header::HOST, format!("127.0.0.1:{}", edge.port()))
                .header("x-monarr-cap-subject", "spoofed")
                .body(Empty::<Bytes>::new())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("x-custom-filter")
            .and_then(|v| v.to_str().ok()),
        Some("active")
    );
    let _ = resp.into_body().collect().await.unwrap();

    // Cancel while `sender` is still alive: graceful_shutdown() must drain well under 2s.
    let started = Instant::now();
    cancel.cancel();
    let _ = handle.task.await;
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "shutdown stalled for {:?}",
        started.elapsed()
    );
    drop(sender);
}

#[tokio::test]
async fn e2e_rate_limiter_returns_429() {
    let (primary_addr, _mock) = spawn_mock_monarr().await;
    let cfg = EdgeConfig {
        bind_addr: "127.0.0.1:0".into(),
        upstream_url: format!("http://{primary_addr}"),
        rate_limit: EdgeRateLimitConfig {
            enabled: true,
            requests_per_sec: 1,
            burst: 2,
            ..EdgeRateLimitConfig::default()
        },
        ..EdgeConfig::default()
    };

    let cancel = CancellationToken::new();
    let handle = start_edge_server(cfg, cancel.clone()).await.unwrap();
    let edge = handle.listen_addr;
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert_eq!(send_http_get(edge, "/livez", &[]).await.0, StatusCode::OK);
    assert_eq!(send_http_get(edge, "/livez", &[]).await.0, StatusCode::OK);
    let (st, h, _) = send_http_get(edge, "/livez", &[]).await;
    assert_eq!(st, StatusCode::TOO_MANY_REQUESTS);
    assert!(h.contains_key("retry-after"));

    cancel.cancel();
    let _ = handle.task.await;
}

fn build_tls_client_trusting_with_alpn(
    cert_path: &std::path::Path,
    alpn_protocols: Vec<Vec<u8>>,
) -> TlsConnector {
    let mut roots = RootCertStore::empty();
    for cert in CertificateDer::pem_file_iter(cert_path).unwrap() {
        roots.add(cert.unwrap()).unwrap();
    }
    // Workspace pins rustls with pure-Rust ring provider.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut client_tls = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    client_tls.alpn_protocols = alpn_protocols;
    TlsConnector::from(Arc::new(client_tls))
}

fn build_tls_client_trusting(cert_path: &std::path::Path) -> TlsConnector {
    build_tls_client_trusting_with_alpn(cert_path, Vec::new())
}

fn generate_self_signed_cert(cert: &std::path::Path, key: &std::path::Path) -> bool {
    let raw_key = key.with_extension("raw.pem");
    let k_status = std::process::Command::new("openssl")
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
    if !k_status.is_ok_and(|s| s.success()) {
        return false;
    }
    let pkcs8_status = std::process::Command::new("openssl")
        .args(["pkcs8", "-topk8", "-nocrypt", "-in"])
        .arg(&raw_key)
        .arg("-out")
        .arg(key)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    if !pkcs8_status.is_ok_and(|s| s.success()) {
        return false;
    }
    let status = std::process::Command::new("openssl")
        .args(["req", "-x509", "-new", "-days", "2", "-key"])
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
    status.is_ok_and(|s| s.success())
}

#[tokio::test]
async fn e2e_tls_handshake_live_hot_reload_mismatch_rejection_and_http_redirect() {
    let tmp = tempfile::tempdir().unwrap();
    let cert1 = tmp.path().join("cert1.pem");
    let key1 = tmp.path().join("key1.pem");
    let cert2 = tmp.path().join("cert2.pem");
    let key2 = tmp.path().join("key2.pem");
    let active_cert = tmp.path().join("active-cert.pem");
    let active_key = tmp.path().join("active-key.pem");

    if !generate_self_signed_cert(&cert1, &key1) || !generate_self_signed_cert(&cert2, &key2) {
        eprintln!("skipping TLS e2e test: openssl CLI unavailable");
        return;
    }

    // Mismatched cert/key pair must be rejected cleanly.
    assert!(
        HotReloadCertResolver::from_pem_files(&cert1, &key2).is_err(),
        "mismatched TLS cert and key must fail validation"
    );

    std::fs::copy(&cert1, &active_cert).unwrap();
    std::fs::copy(&key1, &active_key).unwrap();

    let (primary_addr, _mock) = spawn_mock_monarr().await;
    let cfg = EdgeConfig {
        bind_addr: "127.0.0.1:0".into(),
        http_redirect_bind: Some("127.0.0.1:0".into()),
        upstream_url: format!("http://{primary_addr}"),
        tls: EdgeTlsConfig {
            cert_path: Some(active_cert.clone()),
            key_path: Some(active_key.clone()),
            reload_interval_secs: 1,
            hsts_max_age_secs: 86400,
            ..EdgeTlsConfig::default()
        },
        ..EdgeConfig::default()
    };

    let cancel = CancellationToken::new();
    let handle = start_edge_server(cfg, cancel.clone()).await.unwrap();
    assert!(handle.tls_enabled);
    let redir_addr = handle.redirect_addr.unwrap();

    // 1. Plain HTTP redirect issues 308 to HTTPS port for valid local host,
    // and rejects evil.com/x.local & public IP 203.0.113.66 with 400 (no open redirect!).
    let (r_st, r_h, _) = send_http_get(redir_addr, "/library?sort=title", &[]).await;
    assert_eq!(r_st, StatusCode::PERMANENT_REDIRECT);
    let loc = r_h.get(header::LOCATION).unwrap().to_str().unwrap();
    assert_eq!(
        loc,
        format!(
            "https://127.0.0.1:{}/library?sort=title",
            handle.listen_addr.port()
        )
    );

    for bad_host in ["evil.com/x.local", "203.0.113.66", "evil.example.org"] {
        let (bad_st, bad_h, _) =
            send_http_request(redir_addr, http::Method::GET, "/test", Some(bad_host), &[]).await;
        assert_eq!(
            bad_st,
            StatusCode::BAD_REQUEST,
            "redirect server must reject host {bad_host}"
        );
        assert!(!bad_h.contains_key(header::LOCATION));
    }

    // 2. First TLS handshake trusting cert1.
    let connector1 = build_tls_client_trusting(&cert1);
    let tcp = TcpStream::connect(handle.listen_addr).await.unwrap();
    let tls = connector1
        .connect(ServerName::try_from("localhost").unwrap(), tcp)
        .await
        .unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(tls))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let resp = sender
        .send_request(
            http::Request::builder()
                .uri("/echo-headers")
                .header(
                    header::HOST,
                    format!("localhost:{}", handle.listen_addr.port()),
                )
                .body(Empty::<Bytes>::new())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(header::STRICT_TRANSPORT_SECURITY)
            .and_then(|v| v.to_str().ok()),
        Some("max-age=86400")
    );
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    let echoed: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(echoed["x-forwarded-proto"], "https");

    // 3. Live hot-reload: replace PEM files on disk with cert2 + key2 and verify 2nd TLS handshake trusts cert2!
    tokio::time::sleep(Duration::from_millis(1100)).await;
    std::fs::copy(&cert2, &active_cert).unwrap();
    std::fs::copy(&key2, &active_key).unwrap();

    let connector2 = build_tls_client_trusting(&cert2);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut reloaded = false;
    while tokio::time::Instant::now() < deadline {
        let tcp2 = TcpStream::connect(handle.listen_addr).await.unwrap();
        if let Ok(tls2) = connector2
            .connect(ServerName::try_from("localhost").unwrap(), tcp2)
            .await
        {
            let (mut sender2, conn2) = hyper::client::conn::http1::handshake(TokioIo::new(tls2))
                .await
                .unwrap();
            tokio::spawn(async move {
                let _ = conn2.await;
            });
            let r2 = sender2
                .send_request(
                    http::Request::builder()
                        .uri("/livez")
                        .header(
                            header::HOST,
                            format!("localhost:{}", handle.listen_addr.port()),
                        )
                        .body(Empty::<Bytes>::new())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(r2.status(), StatusCode::OK);
            reloaded = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    assert!(
        reloaded,
        "live TLS cert hot-reload did not serve cert2 within 5s"
    );

    cancel.cancel();
    let _ = handle.task.await;
}

#[tokio::test]
async fn e2e_http2_over_tls_alpn_multiplexed_requests() {
    let tmp = tempfile::tempdir().unwrap();
    let cert = tmp.path().join("h2-cert.pem");
    let key = tmp.path().join("h2-key.pem");
    if !generate_self_signed_cert(&cert, &key) {
        eprintln!("skipping H2 TLS e2e test: openssl CLI unavailable");
        return;
    }

    let (primary_addr, _mock) = spawn_mock_monarr().await;
    let cfg = EdgeConfig {
        bind_addr: "127.0.0.1:0".into(),
        upstream_url: format!("http://{primary_addr}"),
        tls: EdgeTlsConfig {
            cert_path: Some(cert.clone()),
            key_path: Some(key.clone()),
            hsts_max_age_secs: 3600,
            ..EdgeTlsConfig::default()
        },
        ..EdgeConfig::default()
    };

    let cancel = CancellationToken::new();
    let handle = start_edge_server(cfg, cancel.clone()).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    let connector = build_tls_client_trusting_with_alpn(&cert, vec![b"h2".to_vec()]);
    let tcp = TcpStream::connect(handle.listen_addr).await.unwrap();
    let tls = connector
        .connect(ServerName::try_from("localhost").unwrap(), tcp)
        .await
        .unwrap();
    assert_eq!(
        tls.get_ref().1.alpn_protocol(),
        Some(b"h2".as_slice()),
        "TLS handshake must negotiate h2 ALPN"
    );

    let (mut sender, conn) = hyper::client::conn::http2::handshake(
        hyper_util::rt::TokioExecutor::new(),
        TokioIo::new(tls),
    )
    .await
    .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });

    // Send two requests on the same HTTP/2 connection using `:authority` (no explicit Host header).
    let authority = format!("localhost:{}", handle.listen_addr.port());
    let req1 = http::Request::builder()
        .method(http::Method::GET)
        .uri(format!("https://{authority}/echo-headers"))
        .body(Empty::<Bytes>::new())
        .unwrap();
    let req2 = http::Request::builder()
        .method(http::Method::GET)
        .uri(format!("https://{authority}/assets/app.js"))
        .body(Empty::<Bytes>::new())
        .unwrap();

    let (resp1, resp2) = tokio::try_join!(sender.send_request(req1), sender.send_request(req2))
        .expect("HTTP/2 multiplexed requests must succeed");

    assert_eq!(resp1.status(), StatusCode::OK);
    assert_eq!(resp1.version(), http::Version::HTTP_2);
    assert_eq!(
        resp1
            .headers()
            .get(header::STRICT_TRANSPORT_SECURITY)
            .and_then(|v| v.to_str().ok()),
        Some("max-age=3600")
    );
    for forbidden in ["connection", "keep-alive", "transfer-encoding", "upgrade"] {
        assert!(
            !resp1.headers().contains_key(forbidden),
            "H2 response must not include forbidden header '{forbidden}'"
        );
    }
    let body1 = resp1.into_body().collect().await.unwrap().to_bytes();
    let echoed: Value = serde_json::from_slice(&body1).unwrap();
    assert_eq!(echoed["x-forwarded-proto"], "https");
    assert_eq!(echoed["x-forwarded-host"], authority);

    assert_eq!(resp2.status(), StatusCode::OK);
    assert_eq!(resp2.version(), http::Version::HTTP_2);
    let body2 = resp2.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body2[..], b"plain-asset-1");

    cancel.cancel();
    let _ = handle.task.await;
}

#[tokio::test]
async fn e2e_singleflight_cache_coalescing_eight_concurrent_gets() {
    let (primary_addr, mock) = spawn_mock_monarr().await;
    let cfg = EdgeConfig {
        bind_addr: "127.0.0.1:0".into(),
        upstream_url: format!("http://{primary_addr}"),
        ..EdgeConfig::default()
    };

    let cancel = CancellationToken::new();
    let handle = start_edge_server(cfg, cancel.clone()).await.unwrap();
    let edge = handle.listen_addr;
    tokio::time::sleep(Duration::from_millis(100)).await;

    let mut tasks = Vec::new();
    for _ in 0..8 {
        tasks.push(tokio::spawn(async move {
            send_http_get(edge, "/assets/slow-coalesce.js", &[]).await
        }));
    }

    let mut miss_count = 0usize;
    let mut hit_count = 0usize;
    for task in tasks {
        let (st, headers, body) = task.await.unwrap();
        assert_eq!(st, StatusCode::OK);
        assert_eq!(&body[..], b"coalesced-1");
        match headers.get("x-edge-cache").and_then(|v| v.to_str().ok()) {
            Some("MISS") => miss_count += 1,
            Some("HIT") => hit_count += 1,
            other => panic!("unexpected x-edge-cache header: {other:?}"),
        }
    }

    assert_eq!(
        mock.slow_asset_hits.load(Ordering::SeqCst),
        1,
        "8 concurrent GETs must coalesce into 1 upstream hit"
    );
    assert_eq!(miss_count, 1, "exactly 1 leader should report MISS");
    assert_eq!(hit_count, 7, "all 7 followers should receive HIT");

    cancel.cancel();
    let _ = handle.task.await;
}

#[tokio::test]
async fn e2e_strip_cap1_x_api_key_and_preserve_non_cap1_api_key() {
    let (primary_addr, _mock) = spawn_mock_monarr().await;

    let qbit_app = Router::new().route(
        "/echo",
        any(|headers: HeaderMap| async move {
            let mut map = serde_json::Map::new();
            for (k, v) in headers.iter() {
                if let Ok(s) = v.to_str() {
                    map.insert(k.as_str().to_string(), Value::String(s.to_string()));
                }
            }
            Json(Value::Object(map))
        }),
    );
    let qbit_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let qbit_addr = qbit_listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(qbit_listener, qbit_app).await;
    });

    let issuer = DaemonEd25519Key::generate().unwrap();
    let cfg = EdgeConfig {
        bind_addr: "127.0.0.1:0".into(),
        upstream_url: format!("http://{primary_addr}"),
        capmail_auth: EdgeCapmailAuthConfig {
            enabled: true,
            trusted_issuer_pubkeys: vec![issuer.public_key_b64()],
            trusted_issuer_domains: vec!["monarr.local".into()],
            strip_token_upstream: true,
            default_mode: EdgeAuthMode::Passthrough,
            ..EdgeCapmailAuthConfig::default()
        },
        upstreams: vec![EdgeUpstreamRoute {
            name: "qbit".into(),
            path_prefix: "/qbit".into(),
            host: None,
            target_url: format!("http://{qbit_addr}"),
            strip_prefix: true,
            preserve_host: false,
            health_path: None,
            unbuffered: false,
            auth_mode: Some(EdgeAuthMode::Passthrough),
            required_cap1_scope: None,
        }],
        ..EdgeConfig::default()
    };

    let cancel = CancellationToken::new();
    let handle = start_edge_server(cfg, cancel.clone()).await.unwrap();
    let edge = handle.listen_addr;
    tokio::time::sleep(Duration::from_millis(100)).await;

    let cap_tok = mint_test_cap1(&issuer, "qbit-key-1", None, &["edge:upstream:qbit"], 300);

    // 1. X-Api-Key: cap1.* is stripped before forwarding to non-primary upstream.
    let (st1, _, body1) = send_http_get(edge, "/qbit/echo", &[("x-api-key", &cap_tok)]).await;
    assert_eq!(st1, StatusCode::OK);
    let h1: Value = serde_json::from_slice(&body1).unwrap();
    assert!(
        h1.get("x-api-key").is_none(),
        "X-Api-Key: cap1.* must be stripped on non-primary upstream"
    );

    // 2. Authorization: Bearer cap1.* is stripped while unrelated X-Api-Key: qbit-key is preserved.
    let bearer = format!("Bearer {cap_tok}");
    let (st2, _, body2) = send_http_get(
        edge,
        "/qbit/echo",
        &[("authorization", &bearer), ("x-api-key", "qbit-key")],
    )
    .await;
    assert_eq!(st2, StatusCode::OK);
    let h2: Value = serde_json::from_slice(&body2).unwrap();
    assert!(h2.get("authorization").is_none());
    assert_eq!(h2["x-api-key"], "qbit-key");

    cancel.cancel();
    let _ = handle.task.await;
}

#[tokio::test]
async fn e2e_slow_body_idle_timeout_terminates_stalled_upstream() {
    let (primary_addr, _mock) = spawn_mock_monarr().await;
    let cfg = EdgeConfig {
        bind_addr: "127.0.0.1:0".into(),
        upstream_url: format!("http://{primary_addr}"),
        timeouts: EdgeTimeoutsConfig {
            body_idle_timeout_secs: 1,
            ..EdgeTimeoutsConfig::default()
        },
        ..EdgeConfig::default()
    };

    let cancel = CancellationToken::new();
    let handle = start_edge_server(cfg, cancel.clone()).await.unwrap();
    let edge = handle.listen_addr;
    tokio::time::sleep(Duration::from_millis(100)).await;

    let stream = TcpStream::connect(edge).await.unwrap();
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .unwrap();
    tokio::spawn(async move {
        let _ = conn.await;
    });

    let mut resp = sender
        .send_request(
            http::Request::builder()
                .uri("/media/hls/live/stalled.ts")
                .header(header::HOST, format!("127.0.0.1:{}", edge.port()))
                .body(Empty::<Bytes>::new())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // First chunk arrives promptly.
    let first = tokio::time::timeout(Duration::from_secs(2), resp.body_mut().frame())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .into_data()
        .unwrap();
    assert_eq!(&first[..], b"first-chunk");

    // Subsequent stalled body must terminate cleanly after ~1s instead of hanging for 30s.
    let started = Instant::now();
    let rest = tokio::time::timeout(Duration::from_secs(5), resp.into_body().collect())
        .await
        .expect("stalled upstream body must not hang past 5s");
    assert!(
        rest.is_err(),
        "stalled upstream body must terminate with an error after idle timeout"
    );
    assert!(
        started.elapsed() >= Duration::from_millis(800)
            && started.elapsed() < Duration::from_secs(4),
        "unexpected idle timeout duration: {:?}",
        started.elapsed()
    );

    cancel.cancel();
    let _ = handle.task.await;
}

#[tokio::test]
async fn e2e_acme_http01_challenge_serving_and_config_validation() {
    let tmp = tempfile::tempdir().unwrap();
    let cert = tmp.path().join("acme-redir-cert.pem");
    let key = tmp.path().join("acme-redir-key.pem");
    if !generate_self_signed_cert(&cert, &key) {
        eprintln!("skipping ACME HTTP-01 redirect e2e test: openssl CLI unavailable");
        return;
    }

    let (primary_addr, _mock) = spawn_mock_monarr().await;
    let cfg = EdgeConfig {
        bind_addr: "127.0.0.1:0".into(),
        http_redirect_bind: Some("127.0.0.1:0".into()),
        upstream_url: format!("http://{primary_addr}"),
        tls: EdgeTlsConfig {
            cert_path: Some(cert),
            key_path: Some(key),
            ..EdgeTlsConfig::default()
        },
        ..EdgeConfig::default()
    };

    let cancel = CancellationToken::new();
    let handle = start_edge_server(cfg, cancel.clone()).await.unwrap();
    let redir_addr = handle.redirect_addr.unwrap();
    let challenges = handle
        .acme_challenges
        .as_ref()
        .expect("EdgeRunningHandle must expose acme_challenges");

    // 1. Registered HTTP-01 challenge token returns 200 text/plain BEFORE 308 redirect.
    let token = "valid_Token-123_XYZ";
    let key_auth = "valid_Token-123_XYZ.thumbprint_digest_abc";
    challenges.insert(token.to_string(), key_auth.to_string());

    let (st_ok, h_ok, b_ok) = send_http_get(
        redir_addr,
        &format!("/.well-known/acme-challenge/{token}"),
        &[],
    )
    .await;
    assert_eq!(st_ok, StatusCode::OK);
    assert!(
        h_ok.get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.starts_with("text/plain")),
        "ACME HTTP-01 challenge must be served as text/plain"
    );
    assert_eq!(&b_ok[..], key_auth.as_bytes());

    // 2. Unknown token falls through to 308 redirect.
    let (st_unknown, h_unknown, _) = send_http_get(
        redir_addr,
        "/.well-known/acme-challenge/unknown_token_999",
        &[],
    )
    .await;
    assert_eq!(st_unknown, StatusCode::PERMANENT_REDIRECT);
    assert!(h_unknown.contains_key(header::LOCATION));

    // 3. Invalid token characters must NEVER return 200 (either 308 or 400).
    for bad_path in [
        "/.well-known/acme-challenge/bad..token",
        "/.well-known/acme-challenge/bad$token",
        "/.well-known/acme-challenge/",
    ] {
        let (st_bad, _, _) = send_http_get(redir_addr, bad_path, &[]).await;
        assert!(
            st_bad == StatusCode::PERMANENT_REDIRECT || st_bad == StatusCode::BAD_REQUEST,
            "invalid ACME token path '{bad_path}' returned unexpected status {st_bad}"
        );
    }

    // 4. After removal, the previously valid token redirects with 308.
    challenges.remove(token);
    let (st_removed, _, _) = send_http_get(
        redir_addr,
        &format!("/.well-known/acme-challenge/{token}"),
        &[],
    )
    .await;
    assert_eq!(st_removed, StatusCode::PERMANENT_REDIRECT);

    // 5. EdgeAcmeConfig validation rules (missing agree_tos, empty domains, missing http_redirect_bind,
    //    wildcard domain, and valid config via check_edge_config).
    let acme_cache = tmp.path().join("acme-cache");
    let mut bad_tos = EdgeConfig {
        http_redirect_bind: Some("127.0.0.1:8081".into()),
        tls: EdgeTlsConfig {
            acme: EdgeAcmeConfig {
                enabled: true,
                domains: vec!["media.example.com".into()],
                cache_dir: acme_cache.clone(),
                agree_tos: false,
                ..EdgeAcmeConfig::default()
            },
            ..EdgeTlsConfig::default()
        },
        ..EdgeConfig::default()
    };
    assert!(bad_tos.validate().is_err());
    assert!(validate_acme_config(&bad_tos.tls.acme).is_err());

    bad_tos.tls.acme.agree_tos = true;
    bad_tos.tls.acme.domains = vec!["*.example.com".into()];
    assert!(bad_tos.validate().is_err());

    let no_redir = EdgeConfig {
        http_redirect_bind: None,
        tls: EdgeTlsConfig {
            acme: EdgeAcmeConfig {
                enabled: true,
                domains: vec!["media.example.com".into()],
                cache_dir: acme_cache.clone(),
                agree_tos: true,
                ..EdgeAcmeConfig::default()
            },
            ..EdgeTlsConfig::default()
        },
        ..EdgeConfig::default()
    };
    assert!(no_redir.validate().is_err());

    let valid_acme = EdgeConfig {
        http_redirect_bind: Some("127.0.0.1:8081".into()),
        tls: EdgeTlsConfig {
            acme: EdgeAcmeConfig {
                enabled: true,
                domains: vec!["media.example.com".into()],
                contact_emails: vec!["admin@example.com".into()],
                staging: true,
                cache_dir: acme_cache,
                agree_tos: true,
                ..EdgeAcmeConfig::default()
            },
            ..EdgeTlsConfig::default()
        },
        ..EdgeConfig::default()
    };
    check_edge_config(&valid_acme).expect("valid ACME config must pass check_edge_config");

    cancel.cancel();
    let _ = handle.task.await;
}

#[test]
fn parses_monarr_example_toml_with_edge_section() {
    let raw = include_str!("../../../monarr.example.toml");
    let cfg = MonarrConfig::from_toml_str(raw).unwrap();
    cfg.edge.validate().unwrap();
    assert_eq!(cfg.edge.bind_addr, "127.0.0.1:8080");
    assert_eq!(cfg.edge.upstream_url, "http://127.0.0.1:8787");
    assert!(!cfg.edge.capmail_auth.enabled);
}
