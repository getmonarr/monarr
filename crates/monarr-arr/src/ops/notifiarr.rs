use crate::ArrEcosystemRegistry;
use async_trait::async_trait;
use chrono::Utc;
use monarr_core::config::{NotificationChannelConfig, NotificationsModuleConfig};
use monarr_core::{
    redact_embedded_urls, ArrArchetype, ArrModuleMeta, EventBus, LifecycleCoordinator, Module,
    ModuleId, MonarrEvent, NotificationPayload, Result, UiSurfaceSpec,
};
use monarr_db::Database;
use ring::hmac;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use url::Url;

const MAX_DEDUP_KEYS: usize = 1024;

/// Deduplicated event notification router (Notifiarr).
#[derive(Clone)]
pub struct NotificationsEngine {
    cfg: NotificationsModuleConfig,
    db: Database,
    events: EventBus,
    http: reqwest::Client,
    last_sent: Arc<RwLock<HashMap<String, chrono::DateTime<Utc>>>>,
}

impl NotificationsEngine {
    pub fn new(cfg: NotificationsModuleConfig, db: Database, events: EventBus) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent("Monarr/0.1 (+https://github.com/monarr/monarr)")
            .build()
            .unwrap_or_default();
        Self {
            cfg,
            db,
            events,
            http,
            last_sent: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub async fn history(&self) -> Result<Vec<NotificationPayload>> {
        let stored = self.db.get_kv("notifiarr_history").await?;
        Ok(stored
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default())
    }

    pub async fn dispatch(
        &self,
        channel: &str,
        event_kind: &str,
        title: &str,
        message: &str,
        dry_run: Option<bool>,
    ) -> Result<Option<NotificationPayload>> {
        let effective_dry = dry_run.unwrap_or(self.cfg.dry_run);
        let now = Utc::now();
        let dedup_key = format!("{channel}:{event_kind}:{title}");
        {
            let mut guard = self.last_sent.write().await;
            let window = self.cfg.dedup_window_secs;
            guard.retain(|_, ts| (now - *ts).num_seconds().max(0) as u64 <= window);
            if let Some(prev) = guard.get(&dedup_key) {
                let elapsed = (now - *prev).num_seconds().max(0) as u64;
                if elapsed < window {
                    return Ok(None);
                }
            }
            if !guard.contains_key(&dedup_key) && guard.len() >= MAX_DEDUP_KEYS {
                while guard.len() >= MAX_DEDUP_KEYS {
                    if let Some(oldest_k) = guard
                        .iter()
                        .min_by_key(|(_, ts)| *ts)
                        .map(|(k, _)| k.clone())
                    {
                        guard.remove(&oldest_k);
                    } else {
                        break;
                    }
                }
            }
            guard.insert(dedup_key, now);
        }

        let (delivered, delivery_error) = if effective_dry {
            (None, None)
        } else {
            self.deliver_to_channels(channel, event_kind, title, message, now)
                .await
        };

        let payload = NotificationPayload {
            channel: channel.to_string(),
            event_kind: event_kind.to_string(),
            title: title.to_string(),
            message: message.to_string(),
            dry_run: effective_dry,
            created_at: now,
            delivered,
            delivery_error,
        };

        let mut hist = self.history().await.unwrap_or_default();
        hist.insert(0, payload.clone());
        hist.truncate(100);
        if let Ok(v) = serde_json::to_value(&hist) {
            let _ = self.db.set_kv("notifiarr_history", &v).await;
        }

        self.events.publish(MonarrEvent::NotificationDispatched {
            channel: channel.to_string(),
            event_kind: event_kind.to_string(),
            dry_run: effective_dry,
            at: now,
        });

        Ok(Some(payload))
    }

    async fn deliver_to_channels(
        &self,
        channel: &str,
        event_kind: &str,
        title: &str,
        message: &str,
        now: chrono::DateTime<Utc>,
    ) -> (Option<bool>, Option<String>) {
        let matching: Vec<&NotificationChannelConfig> = self
            .cfg
            .channels
            .iter()
            .filter(|ch| {
                ch.enabled
                    && (channel.is_empty()
                        || channel.eq_ignore_ascii_case("default")
                        || ch.name.eq_ignore_ascii_case(channel)
                        || ch.kind.eq_ignore_ascii_case(channel))
            })
            .collect();

        if matching.is_empty() {
            return (
                Some(false),
                Some(format!(
                    "no enabled notification channels matched '{channel}'"
                )),
            );
        }

        let mut successes = 0usize;
        let mut errors: Vec<String> = Vec::new();
        for ch in matching {
            match self
                .send_channel(ch, channel, event_kind, title, message, now)
                .await
            {
                Ok(()) => successes += 1,
                Err(err) => {
                    let clean_err = redact_embedded_urls(&err);
                    warn!(
                        channel = %ch.name,
                        kind = %ch.kind,
                        error = %clean_err,
                        "notification webhook delivery failed"
                    );
                    errors.push(format!("{}: {clean_err}", ch.name));
                }
            }
        }

        let ok = successes > 0 && errors.is_empty();
        let err_opt = if errors.is_empty() {
            None
        } else {
            Some(errors.join("; "))
        };
        (Some(ok), err_opt)
    }

    async fn send_channel(
        &self,
        ch: &NotificationChannelConfig,
        requested_channel: &str,
        event_kind: &str,
        title: &str,
        message: &str,
        now: chrono::DateTime<Utc>,
    ) -> std::result::Result<(), String> {
        let url = validate_webhook_target(&ch.target, ch.allow_local).await?;
        let kind_low = ch.kind.trim().to_ascii_lowercase();
        let (content_type, body_bytes): (&'static str, Vec<u8>) = if kind_low == "pushover" {
            let mut form_pairs: Vec<(String, String)> = Vec::new();
            let mut has_token = false;
            for (k, v) in url.query_pairs() {
                if k == "token" && !v.is_empty() {
                    has_token = true;
                }
                form_pairs.push((k.into_owned(), v.into_owned()));
            }
            if !has_token {
                if let Some(secret) = ch
                    .webhook_secret
                    .as_ref()
                    .map(|s| s.expose_secret().trim())
                    .filter(|s| !s.is_empty())
                {
                    form_pairs.push(("token".to_string(), secret.to_string()));
                }
            }
            form_pairs.push(("title".to_string(), title.to_string()));
            form_pairs.push(("message".to_string(), message.to_string()));
            let encoded = url::form_urlencoded::Serializer::new(String::new())
                .extend_pairs(form_pairs)
                .finish();
            ("application/x-www-form-urlencoded", encoded.into_bytes())
        } else if kind_low == "discord" {
            let body = json!({
                "content": format!("**{title}**\n{message}"),
                "embeds": [{
                    "title": title,
                    "description": message,
                    "color": 3_447_003,
                    "timestamp": now.to_rfc3339(),
                    "footer": { "text": format!("monarr • {event_kind}") },
                }],
            });
            let bytes =
                serde_json::to_vec(&body).map_err(|e| format!("payload serialize error: {e}"))?;
            ("application/json", bytes)
        } else {
            let body = json!({
                "channel": requested_channel,
                "channel_name": ch.name,
                "event_kind": event_kind,
                "title": title,
                "message": message,
                "created_at": now.to_rfc3339(),
            });
            let bytes =
                serde_json::to_vec(&body).map_err(|e| format!("payload serialize error: {e}"))?;
            ("application/json", bytes)
        };

        let mut req = self
            .http
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, content_type);

        if let Some(secret) = ch
            .webhook_secret
            .as_ref()
            .map(|s| s.expose_secret().trim())
            .filter(|s| !s.is_empty())
        {
            let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
            let tag = hmac::sign(&key, &body_bytes);
            req = req.header("X-Monarr-Signature", format!("sha256={}", hex::encode(tag.as_ref())));
        }

        let resp = req
            .body(body_bytes)
            .send()
            .await
            .map_err(|e| format!("request error: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            let body_snippet = resp.text().await.unwrap_or_default();
            let trimmed: String = body_snippet.trim().chars().take(180).collect();
            return Err(if trimmed.is_empty() {
                format!("HTTP {}", status.as_u16())
            } else {
                format!("HTTP {}: {trimmed}", status.as_u16())
            });
        }
        Ok(())
    }

    fn format_event(ev: &MonarrEvent) -> Option<(&'static str, String, String)> {
        match ev {
            MonarrEvent::FileImported {
                catalog_item_id,
                dest_path,
                hardlinked,
                ..
            } => Some((
                "file_imported",
                format!("Imported {catalog_item_id}"),
                format!("{} (hardlinked={hardlinked})", dest_path.display()),
            )),
            MonarrEvent::ReleaseBlocklisted {
                release_title,
                reason,
                ..
            } => Some((
                "release_blocklisted",
                format!("Blocklisted {release_title}"),
                reason.clone(),
            )),
            MonarrEvent::MediaRequested {
                title,
                requested_by,
                ..
            } => Some((
                "media_requested",
                format!("Requested: {title}"),
                format!("Requested by {requested_by}"),
            )),
            _ => None,
        }
    }
}

#[async_trait]
impl LifecycleCoordinator for NotificationsEngine {
    fn meta(&self) -> ArrModuleMeta {
        ArrEcosystemRegistry::all_metadata()
            .into_iter()
            .find(|m| m.id == ModuleId::Notifications)
            .unwrap_or_else(|| ArrModuleMeta {
                id: ModuleId::Notifications,
                archetype: ArrArchetype::RequestsAndOps,
                upstream_projects: vec!["Notifiarr"],
                display_name: "Event Notifications (Notifiarr)",
                shared_foundation: "EventBus subscriber + kv_settings",
                dissimilar_axes: Vec::new(),
                supported_kinds: Vec::new(),
                default_categories: Vec::new(),
                ui_surface: UiSurfaceSpec {
                    primary_tab: "ops",
                    supports_provenance: false,
                    supports_dry_run: true,
                    safety_badges: vec!["secret_redacted"],
                },
            })
    }

    async fn evaluate_dry_run(&self) -> Result<Value> {
        let hist = self.history().await?;
        Ok(json!({
            "dry_run": self.cfg.dry_run,
            "configured_channels": self.cfg.channels.len(),
            "recent_count": hist.len(),
        }))
    }
}

#[async_trait]
impl Module for NotificationsEngine {
    fn id(&self) -> ModuleId {
        ModuleId::Notifications
    }

    fn display_name(&self) -> &'static str {
        "Event Notifications (Notifiarr)"
    }

    fn description(&self) -> &'static str {
        "EventBus notification router with deduplication, redacted secrets, and dry-run log"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        let mut rx = self.events.subscribe();
        loop {
            tokio::select! {
                _ = cancel.cancelled() => break,
                recv = rx.recv() => {
                    match recv {
                        Ok(ev) => {
                            if let Some((kind, title, msg)) = Self::format_event(&ev) {
                                let _ = self.dispatch("default", kind, &title, &msg, None).await;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
        debug!("notifiarr module stopped");
        Ok(())
    }
}

fn is_metadata_or_link_local_ipv4(ip: Ipv4Addr) -> bool {
    ip.is_link_local() || ip.is_unspecified() || ip.is_broadcast() || ip.is_multicast()
}

fn is_private_or_loopback_ipv4(ip: Ipv4Addr) -> bool {
    ip.is_private()
        || ip.is_loopback()
        || (ip.octets()[0] == 100 && (ip.octets()[1] & 0b1100_0000) == 64)
}

fn is_metadata_or_link_local_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_metadata_or_link_local_ipv4(v4);
    }
    ip.is_unspecified() || ip.is_multicast() || (ip.segments()[0] & 0xffc0) == 0xfe80
}

fn is_private_or_loopback_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_private_or_loopback_ipv4(v4);
    }
    ip.is_loopback() || (ip.segments()[0] & 0xfe00) == 0xfc00
}

fn check_ip_allowed(ip: IpAddr, allow_local: bool) -> std::result::Result<(), String> {
    match ip {
        IpAddr::V4(v4) => {
            if is_metadata_or_link_local_ipv4(v4) {
                return Err(format!("blocked metadata/link-local IP {v4}"));
            }
            if !allow_local && is_private_or_loopback_ipv4(v4) {
                return Err(format!("blocked private/loopback IP {v4}"));
            }
        }
        IpAddr::V6(v6) => {
            if is_metadata_or_link_local_ipv6(v6) {
                return Err(format!("blocked metadata/link-local IP {v6}"));
            }
            if !allow_local && is_private_or_loopback_ipv6(v6) {
                return Err(format!("blocked private/loopback IP {v6}"));
            }
        }
    }
    Ok(())
}

async fn validate_webhook_target(
    raw: &str,
    allow_local: bool,
) -> std::result::Result<Url, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("webhook target URL is empty".to_string());
    }
    let parsed = Url::parse(trimmed).map_err(|e| format!("invalid webhook URL: {e}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(format!(
            "unsupported webhook URL scheme '{}'",
            parsed.scheme()
        ));
    }
    let host = parsed
        .host_str()
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .ok_or_else(|| "webhook URL missing host".to_string())?;
    let host_low = host.trim_matches(|c| c == '[' || c == ']').to_ascii_lowercase();
    if host_low == "metadata.google.internal"
        || host_low == "metadata.goog"
        || host_low == "169.254.169.254"
    {
        return Err("blocked cloud metadata endpoint".to_string());
    }
    if let Ok(ip) = host_low.parse::<IpAddr>() {
        check_ip_allowed(ip, allow_local)?;
        return Ok(parsed);
    }
    if !allow_local
        && (host_low == "localhost"
            || host_low.ends_with(".localhost")
            || host_low.ends_with(".local")
            || host_low.ends_with(".internal"))
    {
        return Err(format!("blocked local/internal host '{host}'"));
    }
    let port = parsed.port_or_known_default().unwrap_or(443);
    let addrs = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| format!("DNS resolution failed for '{host}': {e}"))?;
    let mut saw_any = false;
    for sa in addrs {
        saw_any = true;
        check_ip_allowed(sa.ip(), allow_local)?;
    }
    if !saw_any {
        return Err(format!("DNS returned no addresses for '{host}'"));
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::SecretString;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::sync::Mutex;

    #[tokio::test]
    async fn webhook_dispatch_delivers_signed_generic_discord_and_pushover_and_blocks_ssrf() {
        let captured: Arc<Mutex<Vec<(String, Option<String>, String, Vec<u8>)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let cap_clone = Arc::clone(&captured);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let cap = Arc::clone(&cap_clone);
                tokio::spawn(async move {
                    let mut reader = BufReader::new(stream);
                    let mut request_line = String::new();
                    if reader.read_line(&mut request_line).await.unwrap_or(0) == 0 {
                        return;
                    }
                    let path = request_line
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/")
                        .split('?')
                        .next()
                        .unwrap_or("/")
                        .trim_start_matches('/')
                        .to_string();
                    let mut sig: Option<String> = None;
                    let mut ct = String::new();
                    let mut content_len: usize = 0;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                            break;
                        }
                        let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
                        if trimmed.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = trimmed.split_once(':') {
                            let kl = k.trim().to_ascii_lowercase();
                            let val = v.trim().to_string();
                            if kl == "x-monarr-signature" {
                                sig = Some(val);
                            } else if kl == "content-type" {
                                ct = val;
                            } else if kl == "content-length" {
                                content_len = val.parse().unwrap_or(0);
                            }
                        }
                    }
                    let mut body = vec![0u8; content_len];
                    if content_len > 0 {
                        let _ = reader.read_exact(&mut body).await;
                    }
                    let mut stream = reader.into_inner();
                    if path == "fail" {
                        let _ = stream
                            .write_all(b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nboom")
                            .await;
                    } else {
                        cap.lock().await.push((path, sig, ct, body));
                        let _ = stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                            .await;
                    }
                });
            }
        });

        let secret = "super-hmac-secret";
        let cfg = NotificationsModuleConfig {
            dry_run: false,
            dedup_window_secs: 60,
            channels: vec![
                NotificationChannelConfig {
                    name: "generic-hook".into(),
                    kind: "webhook".into(),
                    target: format!("http://{addr}/generic"),
                    webhook_secret: Some(SecretString::new(secret)),
                    enabled: true,
                    allow_local: true,
                },
                NotificationChannelConfig {
                    name: "discord-hook".into(),
                    kind: "discord".into(),
                    target: format!("http://{addr}/discord"),
                    webhook_secret: None,
                    enabled: true,
                    allow_local: true,
                },
                NotificationChannelConfig {
                    name: "pushover-hook".into(),
                    kind: "pushover".into(),
                    target: format!("http://{addr}/pushover?user=u123"),
                    webhook_secret: Some(SecretString::new("po-tok")),
                    enabled: true,
                    allow_local: true,
                },
            ],
            ..Default::default()
        };
        let db = Database::open_in_memory().unwrap();
        let engine = NotificationsEngine::new(cfg, db.clone(), EventBus::default());

        let res = engine
            .dispatch("default", "file_imported", "Imported Dune", "Dune.mkv", Some(false))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(res.delivered, Some(true));
        assert!(res.delivery_error.is_none());

        let got = captured.lock().await;
        assert_eq!(got.len(), 3);

        // Generic webhook + HMAC-SHA256 verification
        let (k0, sig0, ct0, body0) = &got[0];
        assert_eq!(k0, "generic");
        assert_eq!(ct0, "application/json");
        let sig_hex = sig0.as_ref().unwrap().strip_prefix("sha256=").unwrap();
        let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
        assert!(hmac::verify(&key, body0, &hex::decode(sig_hex).unwrap()).is_ok());

        // Discord format
        let (k1, _, _, body1) = &got[1];
        assert_eq!(k1, "discord");
        let v1: Value = serde_json::from_slice(body1).unwrap();
        assert!(v1["content"].as_str().unwrap().contains("Imported Dune"));
        assert_eq!(v1["embeds"][0]["title"], "Imported Dune");

        // Pushover form format
        let (k2, _, ct2, body2) = &got[2];
        assert_eq!(k2, "pushover");
        assert_eq!(ct2, "application/x-www-form-urlencoded");
        let s2 = String::from_utf8_lossy(body2);
        assert!(s2.contains("user=u123"));
        assert!(s2.contains("token=po-tok"));
        assert!(s2.contains("title=Imported+Dune"));

        // SSRF check blocks private/loopback when allow_local=false and always blocks 169.254.169.254
        assert!(validate_webhook_target(&format!("http://{addr}/generic"), false)
            .await
            .is_err());
        assert!(validate_webhook_target("http://169.254.169.254/latest/meta-data", true)
            .await
            .is_err());

        // Non-2xx error is recorded in history
        let err_cfg = NotificationsModuleConfig {
            dry_run: false,
            dedup_window_secs: 60,
            channels: vec![NotificationChannelConfig {
                name: "failing".into(),
                kind: "webhook".into(),
                target: format!("http://{addr}/fail"),
                webhook_secret: None,
                enabled: true,
                allow_local: true,
            }],
            ..Default::default()
        };
        let err_engine = NotificationsEngine::new(err_cfg, db.clone(), EventBus::default());
        let err_res = err_engine
            .dispatch("failing", "test", "Fail Title", "Body", Some(false))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(err_res.delivered, Some(false));
        assert!(err_res
            .delivery_error
            .as_deref()
            .unwrap_or("")
            .contains("HTTP 500"));
    }

    #[tokio::test]
    async fn last_sent_map_prunes_and_stays_bounded_at_1024() {
        let cfg = NotificationsModuleConfig {
            dry_run: true,
            dedup_window_secs: 60,
            channels: Vec::new(),
            ..Default::default()
        };
        let db = Database::open_in_memory().unwrap();
        let engine = NotificationsEngine::new(cfg, db, EventBus::default());
        for i in 0..1100 {
            let _ = engine
                .dispatch("default", "ev", &format!("Title-{i}"), "msg", Some(true))
                .await
                .unwrap();
        }
        let guard = engine.last_sent.read().await;
        assert!(guard.len() <= MAX_DEDUP_KEYS);
    }
}
