use crate::filter::{full_body, BoxBody};
use http::{header, Response, StatusCode};
use http_body_util::{BodyExt, Limited};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::{connect::HttpConnector, Client};
use monarr_core::EdgeConfig;
use serde::Serialize;
use serde_json::json;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use url::Url;

const MAX_PROBE_BODY_BYTES: usize = 8192;

/// Observed health state of a proxied upstream backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", content = "detail", rename_all = "snake_case")]
pub enum UpstreamHealth {
    Unknown,
    Healthy,
    Draining,
    Unhealthy(String),
}

impl UpstreamHealth {
    pub fn is_serving(&self) -> bool {
        matches!(self, Self::Healthy | Self::Unknown)
    }
}

/// Shared registry holding active `/readyz` probe results for primary and named upstreams.
#[derive(Debug, Default)]
pub struct HealthRegistry {
    states: RwLock<HashMap<String, UpstreamHealth>>,
}

impl HealthRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn set(&self, name: &str, state: UpstreamHealth) {
        let mut guard = self.states.write().await;
        guard.insert(name.to_string(), state);
    }

    pub async fn get(&self, name: &str) -> UpstreamHealth {
        let guard = self.states.read().await;
        guard
            .get(name)
            .cloned()
            .unwrap_or(UpstreamHealth::Unknown)
    }

    pub async fn snapshot(&self) -> HashMap<String, UpstreamHealth> {
        self.states.read().await.clone()
    }
}

#[derive(Debug, Clone)]
struct ProbeTarget {
    name: String,
    url: String,
}

fn build_probe_url(base_url: &str, path: &str) -> Option<String> {
    let base = Url::parse(base_url.trim()).ok()?;
    let joined = base.join(path.trim()).ok()?;
    Some(joined.to_string())
}

/// Spawn background active health probing for the primary Monarr upstream and any extra
/// upstreams declaring `health_path`.
pub fn spawn_health_probers(
    cfg: &EdgeConfig,
    registry: Arc<HealthRegistry>,
    client: Client<HttpsConnector<HttpConnector>, BoxBody>,
    cancel: CancellationToken,
) {
    let mut targets = Vec::new();
    if let Some(url) = build_probe_url(&cfg.upstream_url, &cfg.health.readyz_path) {
        targets.push(ProbeTarget {
            name: "primary".to_string(),
            url,
        });
    } else {
        warn!("failed to construct primary upstream health probe URL");
    }
    for u in &cfg.upstreams {
        if let Some(ref hp) = u.health_path {
            if let Some(url) = build_probe_url(&u.target_url, hp) {
                targets.push(ProbeTarget {
                    name: u.name.clone(),
                    url,
                });
            } else {
                warn!(upstream = %u.name, "failed to construct upstream health probe URL");
            }
        }
    }

    let poll_interval = Duration::from_secs(cfg.health.poll_interval_secs.max(1));
    let probe_timeout = Duration::from_millis(cfg.health.probe_timeout_ms.max(100));
    let unhealthy_threshold = cfg.health.unhealthy_threshold.max(1);

    for target in targets {
        let reg = registry.clone();
        let cli = client.clone();
        let tok = cancel.clone();
        tokio::spawn(async move {
            let mut consecutive_failures: u32 = 0;
            let mut prev = UpstreamHealth::Unknown;
            // Perform an immediate initial probe before entering the interval loop.
            let mut first = true;
            loop {
                if !first {
                    tokio::select! {
                        _ = tok.cancelled() => break,
                        _ = tokio::time::sleep(poll_interval) => {}
                    }
                }
                first = false;
                if tok.is_cancelled() {
                    break;
                }

                let outcome = tokio::select! {
                    _ = tok.cancelled() => break,
                    res = probe_once(&cli, &target.url, probe_timeout) => res,
                };
                let next = match outcome {
                    ProbeResult::Healthy => {
                        consecutive_failures = 0;
                        UpstreamHealth::Healthy
                    }
                    ProbeResult::Draining => {
                        consecutive_failures = 0;
                        UpstreamHealth::Draining
                    }
                    ProbeResult::Unhealthy(reason) => {
                        consecutive_failures = consecutive_failures.saturating_add(1);
                        if consecutive_failures >= unhealthy_threshold {
                            UpstreamHealth::Unhealthy(reason)
                        } else {
                            debug!(
                                upstream = %target.name,
                                failures = consecutive_failures,
                                threshold = unhealthy_threshold,
                                reason = %reason,
                                "transient upstream probe failure"
                            );
                            prev.clone()
                        }
                    }
                };

                if next != prev {
                    info!(
                        upstream = %target.name,
                        from = ?prev,
                        to = ?next,
                        "upstream health state transition"
                    );
                    prev = next.clone();
                }
                reg.set(&target.name, next).await;
            }
        });
    }
}

enum ProbeResult {
    Healthy,
    Draining,
    Unhealthy(String),
}

async fn probe_once(
    client: &Client<HttpsConnector<HttpConnector>, BoxBody>,
    url: &str,
    timeout: Duration,
) -> ProbeResult {
    let Ok(uri) = url.parse::<http::Uri>() else {
        return ProbeResult::Unhealthy("invalid probe URI".to_string());
    };
    let req = match http::Request::builder()
        .method(http::Method::GET)
        .uri(uri)
        .header(header::USER_AGENT, "monarr-edge-healthcheck")
        .body(crate::filter::empty_body())
    {
        Ok(r) => r,
        Err(e) => return ProbeResult::Unhealthy(e.to_string()),
    };

    // Apply ONE total timeout covering connect + headers + bounded body drain.
    match tokio::time::timeout(timeout, async {
        let resp = match client.request(req).await {
            Ok(r) => r,
            Err(e) => return ProbeResult::Unhealthy(e.to_string()),
        };

        let status = resp.status();
        if status.is_success() {
            // Drain bounded 2xx body so HTTP/1.1 keep-alive connections return cleanly to the pool.
            let _ = Limited::new(resp.into_body(), MAX_PROBE_BODY_BYTES)
                .collect()
                .await;
            return ProbeResult::Healthy;
        }

        // Read a strictly bounded prefix to detect Monarr's `{"status":"draining"}` response.
        let body_bytes = match Limited::new(resp.into_body(), MAX_PROBE_BODY_BYTES)
            .collect()
            .await
        {
            Ok(collected) => collected.to_bytes(),
            Err(_) => bytes::Bytes::new(),
        };

        if status == StatusCode::SERVICE_UNAVAILABLE {
            if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&body_bytes) {
                if val
                    .get("status")
                    .and_then(|s| s.as_str())
                    .is_some_and(|s| s.eq_ignore_ascii_case("draining"))
                {
                    return ProbeResult::Draining;
                }
            }
        }

        ProbeResult::Unhealthy(format!("HTTP {}", status.as_u16()))
    })
    .await
    {
        Ok(result) => result,
        Err(_) => ProbeResult::Unhealthy("probe timed out".to_string()),
    }
}

/// Build a drain- or outage-aware `503 Service Unavailable` maintenance response.
pub fn maintenance_response(
    accept_header: Option<&str>,
    state: &UpstreamHealth,
    retry_after_secs: u64,
) -> Response<BoxBody> {
    let status_label = match state {
        UpstreamHealth::Draining => "draining",
        _ => "unhealthy",
    };
    let wants_html = accept_header
        .map(|a| a.to_ascii_lowercase().contains("text/html"))
        .unwrap_or(false);

    let (content_type, body) = if wants_html {
        let heading = if matches!(state, UpstreamHealth::Draining) {
            "Monarr is upgrading"
        } else {
            "Monarr is temporarily unavailable"
        };
        let detail = if matches!(state, UpstreamHealth::Draining) {
            "Active requests are draining cleanly. This page will reload automatically."
        } else {
            "Waiting for the Monarr service to report ready."
        };
        let html = format!(
            "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
             <meta http-equiv=\"refresh\" content=\"{retry_after_secs}\">\
             <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
             <title>{heading}</title>\
             <style>body{{margin:0;min-height:100vh;display:grid;place-items:center;\
             background:#0b0f17;color:#e5e7eb;font-family:system-ui,-apple-system,sans-serif;}}\
             .card{{max-width:420px;padding:2rem;border-radius:14px;background:#111827;\
             border:1px solid #1f2937;text-align:center;}}h1{{margin:0 0 .5rem;font-size:1.35rem;}}\
             p{{margin:0;color:#9ca3af;line-height:1.5;}}</style></head>\
             <body><div class=\"card\"><h1>{heading}</h1><p>{detail}</p></div></body></html>"
        );
        ("text/html; charset=utf-8", html)
    } else {
        let payload = json!({
            "status": status_label,
            "service": "monarr-edge",
            "retry_after_secs": retry_after_secs,
        });
        ("application/json", payload.to_string())
    };

    Response::builder()
        .status(StatusCode::SERVICE_UNAVAILABLE)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::RETRY_AFTER, retry_after_secs.to_string())
        .body(full_body(body))
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_probe_urls_with_url_join() {
        assert_eq!(
            build_probe_url("http://127.0.0.1:8787", "/readyz").as_deref(),
            Some("http://127.0.0.1:8787/readyz")
        );
        assert_eq!(
            build_probe_url("http://127.0.0.1:8787/", "/readyz").as_deref(),
            Some("http://127.0.0.1:8787/readyz")
        );
    }
}
