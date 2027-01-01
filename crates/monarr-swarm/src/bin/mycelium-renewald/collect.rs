//! Contact only operator-pinned witnesses. The client can neither name a
//! destination nor supply the credentials, policy, subnet or epoch material.
use axum::body::Bytes;
use base64::{engine::general_purpose::STANDARD, Engine};
use monarr_core::SecretString;
use monarr_swarm::renewal::issuance::Plan;
use reqwest::{header, Client, RequestBuilder, StatusCode, Url};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeSet;
use std::time::Duration;
use tokio::task::JoinSet;
use uuid::Uuid;
use zeroize::Zeroizing;

mod round;

const LIMIT: usize = 8192;
const DEADLINE: Duration = Duration::from_secs(4);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    witnesses: Vec<Endpoint>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Endpoint {
    id: String,
    url: String,
    token: SecretString,
    tls_root_der: String,
}

struct Witness {
    id: Uuid,
    url: Url,
    token: SecretString,
    client: Client,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Route {
    Approval,
    Epoch,
}

pub(super) struct Collector(Vec<Witness>, Route);

impl Collector {
    pub(super) fn open(raw: &[u8]) -> Option<Self> {
        Self::open_route(raw, Route::Approval)
    }

    pub(super) fn open_epoch(raw: &[u8]) -> Option<Self> {
        Self::open_route(raw, Route::Epoch)
    }

    fn open_route(raw: &[u8], route: Route) -> Option<Self> {
        let (minimum, path) = match route {
            Route::Approval => (2, "/approve"),
            Route::Epoch => (3, "/epoch"),
        };
        let config: Config = serde_json::from_slice(raw).ok()?;
        if !(minimum..=8).contains(&config.witnesses.len()) {
            return None;
        }
        let mut origins = BTreeSet::new();
        let mut keys = BTreeSet::new();
        let mut witnesses: Vec<Witness> = Vec::new();
        for endpoint in config.witnesses {
            let id = Uuid::parse_str(&endpoint.id).ok()?;
            let token = endpoint.token.expose_secret();
            if id.to_string() != endpoint.id
                || id.get_version() != Some(uuid::Version::Random)
                || id.get_variant() != uuid::Variant::RFC4122
                || !(32..=4096).contains(&token.len())
                || !token.bytes().all(|b| b.is_ascii_graphic())
                || ["cap1.", "scap1.", "svch1."]
                    .iter()
                    .any(|p| token.starts_with(p))
                || witnesses
                    .iter()
                    .any(|w| w.id == id || w.token == endpoint.token)
            {
                return None;
            }
            // Validate before URL normalization can hide userinfo, traversal
            // or query data. Compare origins after host and port normalization.
            let authority = endpoint.url.strip_prefix("https://")?.strip_suffix(path)?;
            if !authority.bytes().all(|b| b.is_ascii_graphic())
                || authority.contains(['@', '/', '\\', '?', '#', '%'])
            {
                return None;
            }
            let url = Url::parse(&endpoint.url).ok()?;
            let host = url.host_str()?.trim_end_matches('.');
            let port = url.port_or_known_default()?;
            if host.is_empty() || port == 0 || !origins.insert((host.to_owned(), port)) {
                return None;
            }
            // A reissued certificate for the same key is still the same
            // trust anchor. No system roots or ambient proxy settings.
            let der = STANDARD.decode(endpoint.tls_root_der).ok()?;
            let mut roots = rustls::RootCertStore::empty();
            roots.add(der.into()).ok()?;
            if !keys.insert(roots.roots.first()?.subject_public_key_info.to_vec()) {
                return None;
            }
            #[allow(deprecated)]
            let mut tls = rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .ok()?
            .with_root_certificates(roots)
            .with_no_client_auth();
            tls.alpn_protocols = vec![b"http/1.1".to_vec()];
            tls.resumption = rustls::client::Resumption::disabled();
            let client = Client::builder()
                .use_preconfigured_tls(tls)
                .https_only(true)
                .http1_only()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .no_gzip()
                .no_brotli()
                .no_deflate()
                .no_zstd()
                .timeout(DEADLINE)
                .build()
                .ok()?;
            witnesses.push(Witness {
                id,
                url,
                token: endpoint.token,
                client,
            });
        }
        Some(Self(witnesses, route))
    }

    pub(super) fn separate_from(&self, token: &str) -> bool {
        let other = SecretString::new(token);
        self.0.iter().all(|w| w.token != other)
    }

    pub(super) async fn collect(&self, plan: &mut Plan, proposal: &Value) -> Option<()> {
        if self.1 != Route::Approval {
            return None;
        }
        let eligible: Vec<_> = self.0.iter().filter(|w| plan.eligible(w.id)).collect();
        let needed = plan.threshold();
        if eligible.len() < needed || needed < 2 {
            return None;
        }
        let body = proposal_bytes(proposal)?;
        tokio::time::timeout(DEADLINE, async {
            let mut jobs = JoinSet::new();
            for witness in eligible {
                let id = witness.id;
                let request = witness.request(body.clone());
                jobs.spawn(async move { (id, reply(request).await) });
            }
            // Dropping the JoinSet cancels outstanding requests as soon as
            // quorum is met, becomes impossible, or the handler is canceled.
            let mut accepted = 0;
            while let Some(result) = jobs.join_next().await {
                if let Ok((id, Some(response))) = result {
                    if plan.add(id, &response).is_ok() {
                        accepted += 1;
                        if accepted == needed {
                            return Some(());
                        }
                    }
                }
                if accepted + jobs.len() < needed {
                    break;
                }
            }
            None
        })
        .await
        .ok()?
    }
}

fn proposal_bytes(proposal: &Value) -> Option<Bytes> {
    let request = &proposal["request"];
    if proposal.as_object()?.len() != 3
        || !proposal["issued_at"].is_i64()
        || !proposal["lease_id"].is_string()
        || request.as_object()?.len() != 2
        || !request["signature"].is_string()
        || !request["payload"].is_object()
    {
        return None;
    }
    // The plan previously verified the exact signed payload and lease ID.
    let body = serde_json::to_vec(proposal).ok()?;
    (body.len() <= LIMIT).then(|| Bytes::from(body))
}

impl Witness {
    fn request(&self, proposal: Bytes) -> RequestBuilder {
        self.client
            .post(self.url.clone())
            .bearer_auth(self.token.expose_secret())
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CACHE_CONTROL, "no-store")
            .body(proposal)
    }
}

async fn reply(request: RequestBuilder) -> Option<Value> {
    serde_json::from_slice(&reply_bytes(request, LIMIT).await?).ok()
}

async fn reply_bytes(request: RequestBuilder, limit: usize) -> Option<Zeroizing<Vec<u8>>> {
    let mut response = request.send().await.ok()?;
    if response.status() != StatusCode::OK
        || response
            .headers()
            .get_all(header::CONTENT_TYPE)
            .iter()
            .count()
            != 1
        || response.headers().get(header::CONTENT_TYPE)? != "application/json"
        || response.headers().contains_key(header::CONTENT_ENCODING)
        || response.content_length().is_some_and(|n| n > limit as u64)
    {
        return None;
    }
    // Reserve the bounded size once so reallocations don't strand key bytes.
    let mut bytes = Zeroizing::new(Vec::with_capacity(limit));
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > limit - bytes.len() {
            return None;
        }
        bytes.extend_from_slice(&chunk);
    }
    (!bytes.is_empty()).then_some(bytes)
}

#[cfg(test)]
mod tests;
