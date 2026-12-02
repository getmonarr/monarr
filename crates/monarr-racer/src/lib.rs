use async_trait::async_trait;
use base64::Engine as _;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_core::config::{IrcNetworkConfig, RacerConfig, RacerFilterConfig};
use monarr_core::{EventBus, Module, ModuleId, MonarrEvent, Result};
use regex::Regex;
use rustls::pki_types::ServerName;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IrcAnnounce {
    pub tracker: String,
    pub title: String,
    pub download_url: String,
    pub size_bytes: u64,
    pub is_freeleech: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilterMatch {
    pub filter_name: String,
    pub delay_secs: u64,
    pub category: Option<String>,
}

/// Parse standard IRC `PRIVMSG` lines (`:nick!user@host PRIVMSG #chan :message`)
/// into `(sender_nick, channel, body)`.
pub fn parse_irc_privmsg(line: &str) -> Option<(String, String, String)> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let rest = trimmed.strip_prefix(':')?;
    let (prefix, after_prefix) = rest.split_once(' ')?;
    let nick = prefix.split('!').next()?.to_string();
    let after_cmd = after_prefix.strip_prefix("PRIVMSG ")?;
    let (chan, msg) = after_cmd.split_once(" :")?;
    Some((nick, chan.to_string(), msg.to_string()))
}

fn parse_size_to_bytes(raw: &str) -> u64 {
    static SIZE_RE: OnceLock<Regex> = OnceLock::new();
    let re = SIZE_RE.get_or_init(|| {
        Regex::new(r"(?i)(\d+(?:\.\d+)?)\s*(tib|tb|gib|gb|mib|mb|kib|kb|b)\b").unwrap()
    });
    let Some(caps) = re.captures(raw) else {
        return 0;
    };
    let val: f64 = caps
        .get(1)
        .and_then(|m| m.as_str().parse().ok())
        .unwrap_or(0.0);
    let unit = caps
        .get(2)
        .map(|m| m.as_str().to_ascii_lowercase())
        .unwrap_or_default();
    let mult: f64 = match unit.as_str() {
        "tib" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        "tb" => 1_000_000_000_000.0,
        "gib" => 1024.0 * 1024.0 * 1024.0,
        "gb" => 1_000_000_000.0,
        "mib" => 1024.0 * 1024.0,
        "mb" => 1_000_000.0,
        "kib" => 1024.0,
        "kb" => 1_000.0,
        _ => 1.0,
    };
    (val * mult) as u64
}

/// Parse an IRC announce message body into an `IrcAnnounce`.
/// When `custom_regex` is provided, uses named capture groups `title`, `url`,
/// and optional `size` and `fl`.
pub fn parse_announce_body(
    tracker: &str,
    body: &str,
    custom_regex: Option<&str>,
) -> Option<IrcAnnounce> {
    if let Some(pat) = custom_regex {
        let re = Regex::new(pat).ok()?;
        let caps = re.captures(body)?;
        let title = caps.name("title")?.as_str().trim().to_string();
        let download_url = caps.name("url")?.as_str().trim().to_string();
        let size_bytes = caps
            .name("size")
            .map(|m| parse_size_to_bytes(m.as_str()))
            .unwrap_or(0);
        let is_freeleech = caps
            .name("fl")
            .map(|m| !m.as_str().trim().is_empty())
            .unwrap_or(false);
        return Some(IrcAnnounce {
            tracker: tracker.to_string(),
            title,
            download_url,
            size_bytes,
            is_freeleech,
        });
    }

    static URL_RE: OnceLock<Regex> = OnceLock::new();
    static FL_RE: OnceLock<Regex> = OnceLock::new();
    static SIZE_TAG_RE: OnceLock<Regex> = OnceLock::new();
    static PREFIX_RE: OnceLock<Regex> = OnceLock::new();

    let url_re = URL_RE.get_or_init(|| Regex::new(r"https?://\S+").unwrap());
    let fl_re = FL_RE.get_or_init(|| Regex::new(r"(?i)\b(fl|freeleech)\b").unwrap());
    let size_tag_re = SIZE_TAG_RE.get_or_init(|| {
        Regex::new(r"(?i)[\[\(]?\d+(?:\.\d+)?\s*(?:tib|tb|gib|gb|mib|mb|kib|kb|b)[\]\)]?").unwrap()
    });
    let prefix_re =
        PREFIX_RE.get_or_init(|| Regex::new(r"(?i)^(?:new|uploaded|torrent):\s*").unwrap());

    let download_url = url_re
        .find(body)?
        .as_str()
        .trim_end_matches([',', ';', ')'])
        .to_string();
    let size_bytes = parse_size_to_bytes(body);
    let is_freeleech = fl_re.is_match(body);

    let without_url = url_re.replace(body, " ");
    let without_size = size_tag_re.replace_all(&without_url, " ");
    let without_fl = without_size
        .replace("[FL]", " ")
        .replace("[fl]", " ")
        .replace("[Freeleech]", " ")
        .replace("[FREELEECH]", " ");
    let trimmed = prefix_re.replace(without_fl.trim(), "");
    let title = trimmed
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_matches(['-', '|', ':'])
        .trim()
        .to_string();

    if title.is_empty() {
        return None;
    }

    Some(IrcAnnounce {
        tracker: tracker.to_string(),
        title,
        download_url,
        size_bytes,
        is_freeleech,
    })
}

pub fn evaluate_filters(
    announce: &IrcAnnounce,
    filters: &[RacerFilterConfig],
) -> Option<FilterMatch> {
    evaluate_filters_with_rule(announce, filters).map(|(m, _)| m)
}

fn evaluate_filters_with_rule<'a>(
    announce: &IrcAnnounce,
    filters: &'a [RacerFilterConfig],
) -> Option<(FilterMatch, &'a RacerFilterConfig)> {
    let size_mb = announce.size_bytes / (1024 * 1024);
    for f in filters {
        if !f.enabled {
            continue;
        }
        if let Some(ref tr) = f.tracker {
            if !announce.tracker.eq_ignore_ascii_case(tr) {
                continue;
            }
        }
        if f.freeleech_only && !announce.is_freeleech {
            continue;
        }
        if let Some(min) = f.min_size_mb {
            if size_mb < min {
                continue;
            }
        }
        if let Some(max) = f.max_size_mb {
            if size_mb > max {
                continue;
            }
        }
        if let Some(ref inc) = f.title_regex {
            let Ok(re) = Regex::new(inc) else {
                continue;
            };
            if !re.is_match(&announce.title) {
                continue;
            }
        }
        if let Some(ref exc) = f.exclude_regex {
            let Ok(re) = Regex::new(exc) else {
                continue;
            };
            if re.is_match(&announce.title) {
                continue;
            }
        }
        return Some((
            FilterMatch {
                filter_name: f.name.clone(),
                delay_secs: f.delay_secs,
                category: f.category.clone(),
            },
            f,
        ));
    }
    None
}

#[derive(Clone)]
pub struct RacerEngine {
    cfg: RacerConfig,
    events: EventBus,
    grab_history: Arc<Mutex<HashMap<String, VecDeque<DateTime<Utc>>>>>,
}

impl RacerEngine {
    pub fn new(cfg: RacerConfig, events: EventBus) -> Self {
        Self {
            cfg,
            events,
            grab_history: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn process_announce(&self, announce: IrcAnnounce) -> Option<FilterMatch> {
        let (matched, rule) = evaluate_filters_with_rule(&announce, &self.cfg.filters)?;

        if let Some(cap) = rule.max_grabs_per_hour {
            let now = Utc::now();
            let cutoff = now - ChronoDuration::hours(1);
            let mut guard = self.grab_history.lock().unwrap_or_else(|e| e.into_inner());
            let q = guard.entry(matched.filter_name.clone()).or_default();
            while q.front().is_some_and(|t| *t < cutoff) {
                q.pop_front();
            }
            if q.len() >= cap as usize {
                debug!(
                    filter = %matched.filter_name,
                    cap,
                    title = %announce.title,
                    "racer rate limit hit; suppressing announce"
                );
                return None;
            }
            q.push_back(now);
        }

        self.events.publish(MonarrEvent::ReleaseAnnounced {
            source: format!("racer:{}", matched.filter_name),
            tracker: announce.tracker,
            title: announce.title,
            download_url: announce.download_url,
            size_bytes: announce.size_bytes,
            is_freeleech: announce.is_freeleech,
            at: Utc::now(),
        });
        Some(matched)
    }
}

async fn run_irc_network(net: IrcNetworkConfig, engine: RacerEngine, cancel: CancellationToken) {
    let reconnect_delay = Duration::from_secs(net.reconnect_delay_secs.max(1));
    loop {
        if cancel.is_cancelled() {
            break;
        }
        let outcome = connect_and_run_irc(&net, &engine, &cancel).await;
        if cancel.is_cancelled() {
            break;
        }
        if let Err(e) = outcome {
            warn!(network = %net.name, server = %net.server, error = %e, "IRC connection closed; reconnecting");
        } else {
            debug!(network = %net.name, "IRC stream ended; reconnecting");
        }
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(reconnect_delay) => {}
        }
    }
}

async fn connect_and_run_irc(
    net: &IrcNetworkConfig,
    engine: &RacerEngine,
    cancel: &CancellationToken,
) -> std::result::Result<(), String> {
    let tcp = TcpStream::connect((net.server.as_str(), net.port))
        .await
        .map_err(|e| format!("tcp connect failed: {e}"))?;
    if net.use_tls {
        let roots =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let tls_cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("tls protocol config failed: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
        let connector = TlsConnector::from(Arc::new(tls_cfg));
        let server_name = ServerName::try_from(net.server.clone())
            .map_err(|e| format!("invalid TLS server name '{}': {e}", net.server))?;
        let tls_stream = connector
            .connect(server_name, tcp)
            .await
            .map_err(|e| format!("tls handshake failed: {e}"))?;
        handle_irc_io(tls_stream, net, engine, cancel).await
    } else {
        handle_irc_io(tcp, net, engine, cancel).await
    }
}

async fn handle_irc_io<S>(
    stream: S,
    net: &IrcNetworkConfig,
    engine: &RacerEngine,
    cancel: &CancellationToken,
) -> std::result::Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut lines = BufReader::new(read_half).lines();

    let use_sasl = net.sasl_username.is_some() && net.sasl_password.is_some();
    if use_sasl {
        write_half
            .write_all(b"CAP REQ :sasl\r\n")
            .await
            .map_err(|e| e.to_string())?;
    }
    let reg = format!(
        "NICK {}\r\nUSER {} 0 * :{}\r\n",
        net.nick, net.nick, net.nick
    );
    write_half
        .write_all(reg.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    write_half.flush().await.map_err(|e| e.to_string())?;

    let mut joined = false;
    let mut sasl_sent = false;

    loop {
        let line_opt = tokio::select! {
            _ = cancel.cancelled() => {
                let _ = write_half.write_all(b"QUIT :Monarr shutting down\r\n").await;
                let _ = write_half.flush().await;
                return Ok(());
            }
            res = lines.next_line() => res.map_err(|e| e.to_string())?,
        };
        let Some(line) = line_opt else {
            return Ok(());
        };

        if let Some(ping_rest) = line.strip_prefix("PING ") {
            let pong = format!("PONG {ping_rest}\r\n");
            write_half
                .write_all(pong.as_bytes())
                .await
                .map_err(|e| e.to_string())?;
            write_half.flush().await.map_err(|e| e.to_string())?;
            continue;
        }

        if use_sasl
            && !sasl_sent
            && line.contains(" CAP ")
            && line.contains(" ACK ")
            && line.contains("sasl")
        {
            write_half
                .write_all(b"AUTHENTICATE PLAIN\r\n")
                .await
                .map_err(|e| e.to_string())?;
            write_half.flush().await.map_err(|e| e.to_string())?;
            continue;
        }

        if use_sasl && !sasl_sent && line.starts_with("AUTHENTICATE +") {
            if let (Some(user), Some(pass)) = (&net.sasl_username, &net.sasl_password) {
                let raw = format!("\0{user}\0{}", pass.expose_secret());
                let b64 = base64::engine::general_purpose::STANDARD.encode(raw.as_bytes());
                let cmd = format!("AUTHENTICATE {b64}\r\nCAP END\r\n");
                write_half
                    .write_all(cmd.as_bytes())
                    .await
                    .map_err(|e| e.to_string())?;
                write_half.flush().await.map_err(|e| e.to_string())?;
                sasl_sent = true;
            }
            continue;
        }

        if !joined && (line.contains(" 001 ") || line.contains(" 376 ") || line.contains(" 422 ")) {
            joined = true;
            if let Some(ref pw) = net.nickserv_password {
                let ident = format!("PRIVMSG NickServ :IDENTIFY {}\r\n", pw.expose_secret());
                write_half
                    .write_all(ident.as_bytes())
                    .await
                    .map_err(|e| e.to_string())?;
            }
            for chan in &net.channels {
                let join = format!("JOIN {chan}\r\n");
                write_half
                    .write_all(join.as_bytes())
                    .await
                    .map_err(|e| e.to_string())?;
            }
            write_half.flush().await.map_err(|e| e.to_string())?;
            info!(network = %net.name, channels = ?net.channels, "IRC joined announce channels");
            continue;
        }

        if let Some((nick, chan, msg)) = parse_irc_privmsg(&line) {
            let bot_ok = net
                .announce_bot
                .as_deref()
                .map(|b| b.eq_ignore_ascii_case(&nick))
                .unwrap_or(true);
            let chan_ok = net.channels.is_empty()
                || net.channels.iter().any(|c| c.eq_ignore_ascii_case(&chan));
            if bot_ok && chan_ok {
                if let Some(ann) =
                    parse_announce_body(&net.name, &msg, net.announce_regex.as_deref())
                {
                    let _ = engine.process_announce(ann);
                }
            }
        }
    }
}

#[async_trait]
impl Module for RacerEngine {
    fn id(&self) -> ModuleId {
        ModuleId::Racer
    }

    fn display_name(&self) -> &'static str {
        "IRC & RSS Racer (autobrr)"
    }

    fn description(&self) -> &'static str {
        "Real-time IRC announce listener and fast RSS filter engine with freeleech/size/regex rules"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        debug!(
            networks = self.cfg.irc_networks.len(),
            filters = self.cfg.filters.len(),
            "racer module active"
        );
        let mut handles = Vec::with_capacity(self.cfg.irc_networks.len());
        for net in &self.cfg.irc_networks {
            handles.push(tokio::spawn(run_irc_network(
                net.clone(),
                self.clone(),
                cancel.clone(),
            )));
        }
        cancel.cancelled().await;
        for h in handles {
            let _ = h.await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_irc_privmsg_and_matches_freeleech_filter() {
        let line = ":AnnounceBot!bot@irc.tracker.test PRIVMSG #announce :New: Dune.2024.2160p.REMUX [FL]\r\n";
        let (nick, chan, msg) = parse_irc_privmsg(line).unwrap();
        assert_eq!(nick, "AnnounceBot");
        assert_eq!(chan, "#announce");
        assert!(msg.contains("Dune.2024"));

        let filters = vec![RacerFilterConfig {
            name: "4k-fl".into(),
            enabled: true,
            tracker: Some("ptp".into()),
            title_regex: Some(r"(?i)2160p.*remux".into()),
            exclude_regex: Some(r"(?i)cam".into()),
            min_size_mb: Some(1000),
            max_size_mb: Some(100_000),
            freeleech_only: true,
            delay_secs: 0,
            category: Some("movies".into()),
            max_grabs_per_hour: None,
        }];

        let ann = IrcAnnounce {
            tracker: "ptp".into(),
            title: "Dune.2024.2160p.REMUX".into(),
            download_url: "https://ptp.test/dl/1".into(),
            size_bytes: 50 * 1024 * 1024 * 1024,
            is_freeleech: true,
        };
        let hit = evaluate_filters(&ann, &filters).unwrap();
        assert_eq!(hit.filter_name, "4k-fl");
    }

    #[test]
    fn rate_limiter_enforces_max_grabs_per_hour() {
        let events = EventBus::default();
        let cfg = RacerConfig {
            irc_networks: vec![],
            filters: vec![RacerFilterConfig {
                name: "capped-fl".into(),
                enabled: true,
                tracker: None,
                title_regex: Some(r"(?i)2160p".into()),
                exclude_regex: None,
                min_size_mb: None,
                max_size_mb: None,
                freeleech_only: false,
                delay_secs: 0,
                category: None,
                max_grabs_per_hour: Some(2),
            }],
        };
        let engine = RacerEngine::new(cfg, events);
        let ann = IrcAnnounce {
            tracker: "ptp".into(),
            title: "Movie.2024.2160p.REMUX".into(),
            download_url: "https://tracker.test/dl/1.torrent".into(),
            size_bytes: 1024 * 1024 * 1024,
            is_freeleech: true,
        };
        assert!(engine.process_announce(ann.clone()).is_some());
        assert!(engine.process_announce(ann.clone()).is_some());
        assert!(engine.process_announce(ann).is_none());
    }

    #[tokio::test]
    async fn live_irc_client_handles_ping_join_and_publishes_announce() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(socket);
            let mut lines = BufReader::new(r).lines();

            w.write_all(b"PING :nonce123\r\n").await.unwrap();
            w.flush().await.unwrap();

            while let Ok(Some(line)) = lines.next_line().await {
                if line.starts_with("PONG :nonce123") {
                    w.write_all(b":irc.test 001 monarrbot :Welcome\r\n")
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                } else if line.starts_with("JOIN #announce") {
                    w.write_all(
                        b":AnnounceBot!bot@irc.test PRIVMSG #announce :New: Arrival.2016.2160p.REMUX [42.5 GB] [FL] https://tracker.test/dl/99.torrent\r\n",
                    )
                    .await
                    .unwrap();
                    w.flush().await.unwrap();
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        });

        let events = EventBus::default();
        let mut rx = events.subscribe();
        let cfg = RacerConfig {
            irc_networks: vec![IrcNetworkConfig {
                name: "test-tracker".into(),
                server: "127.0.0.1".into(),
                port: addr.port(),
                use_tls: false,
                nick: "monarrbot".into(),
                nickserv_password: None,
                sasl_username: None,
                sasl_password: None,
                channels: vec!["#announce".into()],
                announce_bot: Some("AnnounceBot".into()),
                announce_regex: None,
                reconnect_delay_secs: 1,
            }],
            filters: vec![RacerFilterConfig {
                name: "uhd-fl".into(),
                enabled: true,
                tracker: Some("test-tracker".into()),
                title_regex: Some(r"(?i)2160p.*remux".into()),
                exclude_regex: None,
                min_size_mb: Some(1000),
                max_size_mb: None,
                freeleech_only: true,
                delay_secs: 0,
                category: None,
                max_grabs_per_hour: Some(10),
            }],
        };

        let engine = RacerEngine::new(cfg, events);
        let cancel = CancellationToken::new();
        let cancel_run = cancel.clone();
        let task = tokio::spawn(async move {
            let _ = engine.run(cancel_run).await;
        });

        let ev = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .unwrap()
            .unwrap();
        match ev {
            MonarrEvent::ReleaseAnnounced {
                tracker,
                title,
                download_url,
                is_freeleech,
                ..
            } => {
                assert_eq!(tracker, "test-tracker");
                assert!(title.contains("Arrival.2016.2160p.REMUX"));
                assert_eq!(download_url, "https://tracker.test/dl/99.torrent");
                assert!(is_freeleech);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        cancel.cancel();
        let _ = task.await;
    }
}
