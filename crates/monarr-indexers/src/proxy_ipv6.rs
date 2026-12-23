//! reqwest 0.12.28 passes bracketed URI hosts to rustls after CONNECT and
//! SOCKS. Keep its Hyper proxy connectors and supply the typed IPv6 address
//! to origin TLS. Only explicitly proxied HTTPS GETs to literals enter here.
use crate::{validate_proxy_url, DEFAULT_CONNECT_TIMEOUT};
use hyper::{header, Uri};
use hyper_util::{
    client::{
        legacy::connect::{
            dns::Name,
            proxy::{SocksV5, Tunnel},
            HttpConnector,
        },
        proxy::matcher::Matcher,
    },
    rt::TokioIo,
};
use monarr_kernel::http::{validate_http_url_with_policy, IpScopePolicy, SsrfValidatingResolver};
use reqwest::{dns::Resolve, Body, Request, RequestBuilder, Response};
use std::{net::Ipv6Addr, sync::Arc, time::Duration};
use tokio::time::{timeout, timeout_at, Instant};
use tokio_rustls::{
    rustls::{self, pki_types::ServerName},
    TlsConnector,
};
use tokio_util::either::Either;
use tower::{service_fn, Service};
use url::{Host, Position};

#[cfg(test)]
tokio::task_local!(pub(crate) static TEST_ROOT: rustls::pki_types::CertificateDer<'static>);

pub(super) async fn send(builder: RequestBuilder, proxy: Option<&str>) -> Result<Response, String> {
    let (client, req) = builder.build_split();
    let req = req.map_err(|e| e.without_url().to_string())?;
    if let (Some(proxy), "https", Some(Host::Ipv6(ip))) = (
        proxy.map(str::trim).filter(|p| !p.is_empty()),
        req.url().scheme(),
        req.url().host(),
    ) {
        let budget = req.timeout().copied().unwrap_or(Duration::from_secs(20));
        let deadline = Instant::now()
            .checked_add(budget)
            .ok_or("invalid request timeout")?;
        return timeout_at(deadline, via_proxy(req, proxy, ip, deadline))
            .await
            .map_err(|_| "proxied request timed out")?
            .map_err(str::to_owned);
    }
    #[cfg(test)]
    let client = if crate::proxy_tests::has_fixture_root() {
        proxy
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .and_then(|purl| crate::IndexerHub::build_custom_proxy_client("test-proxy", purl))
            .unwrap_or(client)
    } else {
        client
    };
    client
        .execute(req)
        .await
        .map_err(|e| e.without_url().to_string())
}

async fn via_proxy(
    request: Request,
    proxy: &str,
    ip: Ipv6Addr,
    deadline: Instant,
) -> Result<Response, &'static str> {
    const INVALID: &str = "invalid IPv6 proxy route";
    if request.method() != reqwest::Method::GET || request.body().is_some() {
        return Err(INVALID);
    }
    let url = request.url();
    validate_http_url_with_policy(url.as_str(), IpScopePolicy::AllowPrivateButBlockMetadata)
        .map_err(|_| INVALID)?;
    let authority = &url[Position::BeforeHost..Position::AfterPort];
    let dst: Uri = format!("https://{authority}/")
        .parse()
        .map_err(|_| INVALID)?;
    let mut endpoint = validate_proxy_url(proxy).map_err(|_| INVALID)?;
    let socks = match endpoint.scheme() {
        "socks4" | "socks4a" => return Err("SOCKS4 cannot route an IPv6 literal"),
        "socks5" | "socks5h" => true,
        "http" | "https" => false,
        _ => return Err(INVALID),
    };
    if socks && endpoint.port().is_none() {
        endpoint.set_port(Some(1080)).map_err(|_| INVALID)?;
    }
    let route = Matcher::builder()
        .all(endpoint.as_str())
        .build()
        .intercept(&dst)
        .ok_or(INVALID)?;
    let roots = rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    #[cfg(test)]
    let roots = {
        let mut roots = roots;
        if let Ok(cert) = TEST_ROOT.try_with(Clone::clone) {
            roots.add(cert).map_err(|_| INVALID)?;
        }
        roots
    };
    // Workspace pins ring to avoid aws-lc-rs C/assembly toolchain in static musl builds.
    #[allow(deprecated)]
    let tls = Arc::new(
        rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|_| INVALID)?
        .with_root_certificates(roots)
        .with_no_client_auth(),
    );
    let dial = async {
        let mut http = HttpConnector::new_with_resolver(service_fn(|host: Name| async move {
            SsrfValidatingResolver::allow_private_block_metadata()
                .resolve(host.as_str().parse()?)
                .await
        }));
        http.enforce_http(false);
        let endpoint = route.uri().clone();
        let channel = if socks {
            let mut service = SocksV5::new(endpoint, http);
            if let Some((user, pass)) = route.raw_auth() {
                service = service.with_auth(user.to_owned(), pass.to_owned());
            }
            Either::Left(TokioIo::new(
                service
                    .call(dst)
                    .await
                    .map_err(|_| "SOCKS5 connection failed")?,
            ))
        } else {
            let mut service = Tunnel::new(
                endpoint,
                hyper_rustls::HttpsConnector::from((http, tls.clone())),
            );
            if let Some(auth) = route.basic_auth() {
                service = service.with_auth(auth.clone());
            }
            Either::Right(TokioIo::new(
                service
                    .call(dst)
                    .await
                    .map_err(|_| "proxy CONNECT failed")?,
            ))
        };
        TlsConnector::from(tls)
            .connect(ServerName::from(ip), channel)
            .await
            .map_err(|_| "IPv6 origin TLS verification failed")
    };
    let stream = timeout(DEFAULT_CONNECT_TIMEOUT, dial)
        .await
        .map_err(|_| "proxy connect timeout")??;
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|_| "proxy connection failed")?;
    let mut get = hyper::Request::get(&url[Position::BeforePath..Position::AfterQuery])
        .body(Body::default())
        .map_err(|_| INVALID)?;
    let headers = get.headers_mut();
    headers.clone_from(request.headers());
    for key in [
        header::PROXY_AUTHORIZATION,
        header::CONTENT_LENGTH,
        header::TRANSFER_ENCODING,
        header::UPGRADE,
    ] {
        headers.remove(key);
    }
    headers.insert(header::HOST, authority.parse().map_err(|_| INVALID)?);
    headers.insert(
        header::CONNECTION,
        header::HeaderValue::from_static("close"),
    );
    headers.insert(
        header::ACCEPT_ENCODING,
        header::HeaderValue::from_static("identity"),
    );
    headers
        .entry(header::USER_AGENT)
        .or_insert(header::HeaderValue::from_static("Monarr/0.1.0"));
    // Preserve streaming and the original request deadline through the
    // existing bounded readers. No redirects or retries occur in this layer.
    tokio::spawn(async move {
        let _ = timeout_at(deadline, connection).await;
    });
    let response = sender
        .send_request(get)
        .await
        .map_err(|_| "IPv6 proxy request failed")?;
    Ok(response.map(Body::wrap).into())
}
