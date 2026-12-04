use async_trait::async_trait;
use base64::Engine as _;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_core::config::{IrcNetworkConfig, RacerConfig, RacerFilterConfig};
use monarr_core::{
    redact_url_secrets, EventBus, Module, ModuleId, MonarrError, MonarrEvent, Result, SecretString,
};
use quick_xml::events::Event as XmlEvent;
use quick_xml::Reader;
use regex::Regex;
use rustls::pki_types::ServerName;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio_rustls::TlsConnector;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

const RECENT_ANNOUNCE_CAP: usize = 50;
const CHANNEL_TRANSCRIPT_CAP: usize = 50;
const OUTBOUND_AUDIT_CAP: usize = 50;

/// Proof that an outbound IRC `PRIVMSG` originated from an authenticated inbound email reply.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmailBridgeReplyProof {
    pub email_uid: u64,
    pub thread_id: String,
    pub sender_email: String,
}

#[derive(Debug, Clone)]
struct AuthorizedIrcOutbound {
    pub target: String,
    pub line: String,
    pub proof: EmailBridgeReplyProof,
}

/// Audit entry recorded whenever an email-authorized reply is written to IRC.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboundAuditEntry {
    pub at: DateTime<Utc>,
    pub network: String,
    pub target: String,
    pub email_uid: u64,
    pub thread_id: String,
    pub sender_email: String,
    pub preview: String,
}

/// Live ring-buffered IRC channel transcript line for status inspection and screen grabs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelTranscriptLine {
    pub at: DateTime<Utc>,
    pub kind: String,
    pub sender: String,
    pub text: String,
    pub is_self: bool,
    pub authorized_email_uid: Option<u64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BtnAnnounceMetadata {
    pub category: Option<String>,
    pub series: Option<String>,
    pub release_title: Option<String>,
    pub fasttorrent: bool,
    pub foreign: bool,
    pub dual_audio: bool,
    pub uploader: Option<String>,
    pub resolution: Option<String>,
    pub source: Option<String>,
    pub codec: Option<String>,
    pub container: Option<String>,
    pub tvdb_id: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IrcAnnounce {
    pub tracker: String,
    pub title: String,
    pub download_url: String,
    pub size_bytes: u64,
    pub is_freeleech: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<BtnAnnounceMetadata>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilterMatch {
    pub filter_name: String,
    pub delay_secs: u64,
    pub category: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObservedAnnounce {
    pub tracker: String,
    pub title: String,
    pub download_url: String,
    pub size_bytes: u64,
    pub is_freeleech: bool,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NetworkTelemetry {
    pub connected: bool,
    pub tracker_preset: String,
    pub server: String,
    pub port: u16,
    pub nick: String,
    pub join_on_invite_only: bool,
    pub configured_channels: Vec<String>,
    pub joined_channels: BTreeSet<String>,
    pub reconnect_count: u64,
    pub announces_seen: u64,
    pub invites_sent_last_hour: usize,
    pub last_connected_at: Option<DateTime<Utc>>,
    pub last_announce_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
}

/// Strip mIRC color/bold/italic/underline/reverse/reset control codes cleanly.
pub fn strip_irc_formatting(raw: &str) -> String {
    static COLOR_RE: OnceLock<Regex> = OnceLock::new();
    let re = COLOR_RE.get_or_init(|| {
        Regex::new(r"\x03(?:\d{1,2}(?:,\d{1,2})?)?|\x04[0-9A-Fa-f]{0,6}(?:,[0-9A-Fa-f]{0,6})?|[\x02\x0f\x16\x1d\x1f]").unwrap()
    });
    re.replace_all(raw, "").into_owned()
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

/// Parse IRC `INVITE` lines (`:bot!user@host INVITE target :#channel` or `INVITE target #channel`)
/// into `(sender_nick, channel)`.
pub fn parse_irc_invite(line: &str) -> Option<(String, String)> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let rest = trimmed.strip_prefix(':')?;
    let (prefix, after_prefix) = rest.split_once(' ')?;
    let sender = prefix.split('!').next()?.to_string();
    let after_cmd = after_prefix.strip_prefix("INVITE ")?;
    let (_target, chan_part) = after_cmd.split_once(' ')?;
    let channel = chan_part.trim().trim_start_matches(':').trim().to_string();
    if channel.is_empty() {
        return None;
    }
    Some((sender, channel))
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

fn extract_torrent_id(body: &str) -> Option<String> {
    static TORRENTID_RE: OnceLock<Regex> = OnceLock::new();
    static ACTION_DL_ID_RE: OnceLock<Regex> = OnceLock::new();
    static DOWNLOAD_ID_RE: OnceLock<Regex> = OnceLock::new();
    let tid_re = TORRENTID_RE.get_or_init(|| Regex::new(r"(?i)\btorrentid=(\d+)").unwrap());
    if let Some(caps) = tid_re.captures(body) {
        return caps.get(1).map(|m| m.as_str().to_string());
    }
    // BTN Line 4 carries groupId (`id=7338`) and torrentId (`action=download&id=9116`);
    // prefer `action=download&...id=` so we never mistake groupId for torrentId.
    let action_re = ACTION_DL_ID_RE
        .get_or_init(|| Regex::new(r"(?i)action=download&(?:[^&\s]*&)*id=(\d+)").unwrap());
    if let Some(caps) = action_re.captures(body) {
        return caps.get(1).map(|m| m.as_str().to_string());
    }
    let dl_re = DOWNLOAD_ID_RE.get_or_init(|| {
        Regex::new(r"(?i)(?:download\.php\?id=|torrents\.php\?(?:[^&\s]*&)*id=)(\d+)").unwrap()
    });
    dl_re
        .captures(body)
        .and_then(|c| c.get(1).map(|m| m.as_str().to_string()))
}

fn is_non_torrent_url(url_lower: &str) -> bool {
    const NON_TORRENT_PATHS: &[&str] = &[
        "requests.php",
        "forums.php",
        "collages.php",
        "user.php",
        "wiki.php",
        "staff.php",
        "blog.php",
        "rules.php",
        "kb.php",
        "inbox.php",
        "comments.php",
        "reports.php",
    ];
    NON_TORRENT_PATHS.iter().any(|p| url_lower.contains(p))
}

fn is_non_release_irc_message(clean: &str) -> bool {
    static NOTICE_RE: OnceLock<Regex> = OnceLock::new();
    let notice_re = NOTICE_RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|[\[\|\s:])(?:new\s+request|filled\s+request|request\s+filled|new\s+collage|new\s+forum(?:\s+(?:post|thread|topic))?|forum\s+(?:post|thread|topic))\b|(?i)^forum(?:\s*[:!\[|]|\s+)|(?i)\[\s*(?:request|forum|collage)\s*\]",
        )
        .unwrap()
    });
    if notice_re.is_match(clean.trim()) {
        return true;
    }
    let lower = clean.to_ascii_lowercase();
    is_non_torrent_url(&lower)
}

fn extract_valid_torrent_url(clean: &str) -> Option<String> {
    static URL_RE: OnceLock<Regex> = OnceLock::new();
    let url_re = URL_RE.get_or_init(|| Regex::new(r"https?://\S+").unwrap());
    for m in url_re.find_iter(clean) {
        let candidate = m.as_str().trim_end_matches([',', ';', ')', ']', '\'', '"']);
        let lower = candidate.to_ascii_lowercase();
        if is_non_torrent_url(&lower) {
            continue;
        }
        let is_torrent_link = (lower.contains("torrents.php")
            && (lower.contains("torrentid=")
                || lower.contains("action=download")
                || lower.contains("id=")))
            || (lower.contains("download.php") && (lower.contains("id=") || lower.contains("tid=")))
            || (lower.contains("details.php") && (lower.contains("id=") || lower.contains("tid=")))
            || lower.contains("/torrent/")
            || lower.contains("/torrents/")
            || lower.contains("/download/")
            || lower.contains("/dl/")
            || lower.contains(".torrent")
            || lower.contains("torrentid=")
            || lower.contains("action=download");
        if is_torrent_link {
            return Some(candidate.to_string());
        }
    }
    None
}

fn extract_btn_torrent_id(clean: &str) -> Option<String> {
    static URL_RE: OnceLock<Regex> = OnceLock::new();
    let url_re = URL_RE.get_or_init(|| Regex::new(r"https?://\S+").unwrap());
    let has_btn_torrent_url = url_re.find_iter(clean).any(|m| {
        let lower = m
            .as_str()
            .trim_end_matches([',', ';', ')', ']', '\'', '"'])
            .to_ascii_lowercase();
        !is_non_torrent_url(&lower)
            && lower.contains("torrents.php")
            && (lower.contains("torrentid=")
                || lower.contains("action=download")
                || lower.contains("id="))
    });
    if !has_btn_torrent_url {
        return None;
    }
    extract_torrent_id(clean)
}

#[derive(Debug, Clone)]
struct PendingBtnAnnounce {
    tracker: String,
    release_name: String,
    size_bytes: u64,
    metadata: BtnAnnounceMetadata,
    started_at: Instant,
}

fn extract_bracket_field(line: &str, key: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    let needle = format!("{}:", key.to_ascii_lowercase());
    let start = lower.find(&needle)? + needle.len();
    let rest = &line[start..];
    let end = rest.find(']').unwrap_or(rest.len());
    let val = rest[..end].trim();
    if val.is_empty() {
        None
    } else {
        Some(val.to_string())
    }
}

fn enrich_btn_metadata(meta: &mut BtnAnnounceMetadata, text: &str) {
    let low = text.to_ascii_lowercase();
    if low.contains("[ episode ]") || low.contains(" | episode |") || low.starts_with("episode ") {
        meta.category = Some("Episode".to_string());
    } else if low.contains("[ season ]")
        || low.contains(" | season |")
        || low.starts_with("season ")
    {
        meta.category = Some("Season".to_string());
    }
    if low.contains("fasttorrent") {
        meta.fasttorrent = true;
    }
    if low.contains("foreign") {
        meta.foreign = true;
    }
    if low.contains("dual audio") || low.contains("dual-audio") || low.contains("dualaudio") {
        meta.dual_audio = true;
    }
    if meta.uploader.is_none() {
        if let Some(up) = extract_bracket_field(text, "Uploader") {
            let cleaned = up.split('|').next().unwrap_or("").trim().to_string();
            if !cleaned.is_empty() {
                meta.uploader = Some(cleaned);
            }
        }
    }
    if meta.tvdb_id.is_none() {
        if let Some(tvdb) = extract_bracket_field(text, "TVDB") {
            let digits: String = tvdb.chars().take_while(|c| c.is_ascii_digit()).collect();
            meta.tvdb_id = digits.parse::<u64>().ok();
        }
    }
    if meta.release_title.is_none() {
        meta.release_title = extract_bracket_field(text, "Title");
    }
    if meta.series.is_none() {
        meta.series = extract_bracket_field(text, "Series");
    }
    for res in ["2160p", "1080p", "1080i", "720p"] {
        if low.contains(res) && meta.resolution.is_none() {
            meta.resolution = Some(res.to_string());
        }
    }
    for src in ["web-dl", "webrip", "hdtv", "bluray", "bdrip"] {
        if low.contains(src) && meta.source.is_none() {
            meta.source = Some(src.to_string());
        }
    }
    for codec in ["h.265", "x265", "hevc", "h.264", "x264", "av1"] {
        if low.contains(codec) && meta.codec.is_none() {
            meta.codec = Some(codec.to_string());
        }
    }
    for cont in ["mkv", "mp4", "avi", "m2ts"] {
        if low.contains(cont) && meta.container.is_none() {
            meta.container = Some(cont.to_string());
        }
    }
}

/// Stateful multi-line accumulator for BTN's 4-line `Barney` announce blocks in `#BTN-Announce`.
#[derive(Debug, Default)]
pub struct BtnMultiLineAssembler {
    pending: Option<PendingBtnAnnounce>,
}

impl BtnMultiLineAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    pub fn flush_stale(&mut self, max_age: Duration) -> Option<IrcAnnounce> {
        let is_stale = self
            .pending
            .as_ref()
            .is_some_and(|p| p.started_at.elapsed() >= max_age);
        if !is_stale {
            return None;
        }
        self.pending.take().map(|p| IrcAnnounce {
            tracker: p.tracker,
            title: p.release_name,
            download_url: "irc://btn/announce".to_string(),
            size_bytes: p.size_bytes,
            is_freeleech: true,
            metadata: Some(p.metadata),
        })
    }

    pub fn feed(&mut self, net: &IrcNetworkConfig, raw_body: &str) -> Vec<IrcAnnounce> {
        let is_btn_preset = net.announce_regex.is_none()
            && net
                .tracker_preset
                .as_deref()
                .map(|p| p.trim().eq_ignore_ascii_case("btn"))
                .unwrap_or(false);
        if !is_btn_preset {
            return parse_announce_for_network(net, raw_body)
                .into_iter()
                .collect();
        }

        let clean_owned = strip_irc_formatting(raw_body);
        let clean = clean_owned.trim();
        if clean.is_empty() {
            return Vec::new();
        }

        static LINE1_RE: OnceLock<Regex> = OnceLock::new();
        static LINE2_RE: OnceLock<Regex> = OnceLock::new();
        let line1_re = LINE1_RE
            .get_or_init(|| Regex::new(r"(?i)^NOW BROADCASTING!\s*\[\s*(.+?)\s*\]$").unwrap());
        let line2_re =
            LINE2_RE.get_or_init(|| Regex::new(r"(?i)^\[ Title: .* \] \[ Series: .* \]$").unwrap());

        let mut emitted = Vec::new();
        if let Some(caps) = line1_re.captures(clean) {
            if let Some(prev) = self.pending.take() {
                emitted.push(IrcAnnounce {
                    tracker: prev.tracker,
                    title: prev.release_name,
                    download_url: "irc://btn/announce".to_string(),
                    size_bytes: prev.size_bytes,
                    is_freeleech: true,
                    metadata: Some(prev.metadata),
                });
            }
            if let Some(rel) = caps.get(1).map(|m| m.as_str().trim().to_string()) {
                if !rel.is_empty() {
                    let mut meta = BtnAnnounceMetadata::default();
                    enrich_btn_metadata(&mut meta, &rel);
                    self.pending = Some(PendingBtnAnnounce {
                        tracker: net.name.clone(),
                        release_name: rel,
                        size_bytes: 0,
                        metadata: meta,
                        started_at: Instant::now(),
                    });
                }
            }
            return emitted;
        }

        if let Some(ref mut p) = self.pending {
            if line2_re.is_match(clean) {
                enrich_btn_metadata(&mut p.metadata, clean);
                return emitted;
            }
            if !is_non_release_irc_message(clean)
                && (clean.contains("torrents.php")
                    || clean.contains("action=download")
                    || clean.contains("torrentid="))
            {
                enrich_btn_metadata(&mut p.metadata, clean);
                if let Some(id) = extract_torrent_id(clean) {
                    let finished = self.pending.take().unwrap();
                    emitted.push(IrcAnnounce {
                        tracker: finished.tracker,
                        title: finished.release_name,
                        download_url: format!("irc://btn/torrent/{id}"),
                        size_bytes: finished.size_bytes,
                        is_freeleech: true,
                        metadata: Some(finished.metadata),
                    });
                    return emitted;
                }
            }
            enrich_btn_metadata(&mut p.metadata, clean);
            let sz = parse_size_to_bytes(clean);
            if sz > 0 {
                p.size_bytes = sz;
            }
            return emitted;
        }

        if !is_non_release_irc_message(clean)
            && clean.contains(" | ")
            && clean.to_ascii_lowercase().contains("torrents.php")
        {
            if let Some(ann) = parse_btn_announce(&net.name, clean) {
                emitted.push(ann);
            }
        }
        emitted
    }
}

/// Case-insensitive ASCII word-boundary nick mention match (`testusr`, `@testusr`, `testusr:`).
pub fn message_mentions_nick(clean_msg: &str, nick: &str) -> bool {
    let needle = nick.trim();
    if needle.is_empty() || clean_msg.is_empty() {
        return false;
    }
    let hay_lower = clean_msg.to_ascii_lowercase();
    let needle_lower = needle.to_ascii_lowercase();
    let bytes = hay_lower.as_bytes();
    let nlen = needle_lower.len();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_' || b == b'-';

    let mut offset = 0;
    while let Some(pos) = hay_lower[offset..].find(&needle_lower) {
        let start = offset + pos;
        let end = start + nlen;
        let left_ok = start == 0 || !is_ident(bytes[start - 1]);
        let right_ok = end == bytes.len() || !is_ident(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        offset = start + 1;
        while offset < bytes.len() && !hay_lower.is_char_boundary(offset) {
            offset += 1;
        }
        if offset >= bytes.len() {
            break;
        }
    }
    false
}

fn known_tracker_network(net: &IrcNetworkConfig) -> Option<&'static str> {
    let preset = net
        .tracker_preset
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let name = net.name.trim().to_ascii_lowercase();
    for candidate in [preset.as_str(), name.as_str()] {
        match candidate {
            "btn" | "broadcasthenet" => return Some("btn"),
            "ptp" | "passthepopcorn" => return Some("ptp"),
            "hdbits" | "hdb" => return Some("hdbits"),
            "bhd" | "beyondhd" => return Some("bhd"),
            _ => {}
        }
    }
    None
}

fn is_announce_sender_allowed(net: &IrcNetworkConfig, nick: &str) -> bool {
    if nick.eq_ignore_ascii_case(&net.nick) {
        return false;
    }
    if let Some(bot) = net
        .announce_bot
        .as_deref()
        .map(str::trim)
        .filter(|b| !b.is_empty())
    {
        return bot.eq_ignore_ascii_case(nick);
    }
    if net.announce_regex.is_some() {
        return true;
    }
    match known_tracker_network(net) {
        Some("btn") => nick.eq_ignore_ascii_case("Barney") || nick.eq_ignore_ascii_case("BroBot"),
        Some("ptp") => nick.eq_ignore_ascii_case("Hummingbird"),
        Some("hdbits") => nick.eq_ignore_ascii_case("HDBits") || nick.eq_ignore_ascii_case("Announce"),
        Some("bhd") => {
            nick.eq_ignore_ascii_case("BHD")
                || nick.eq_ignore_ascii_case("BeyondHD")
                || nick.eq_ignore_ascii_case("Announce")
        }
        _ => true,
    }
}

fn is_ignored_mention_sender(sender: &str, net: &IrcNetworkConfig) -> bool {
    if sender.eq_ignore_ascii_case(&net.nick) {
        return true;
    }
    if net
        .announce_bot
        .as_deref()
        .is_some_and(|b| b.eq_ignore_ascii_case(sender))
    {
        return true;
    }
    if net
        .invite_bot
        .as_deref()
        .is_some_and(|b| b.eq_ignore_ascii_case(sender))
    {
        return true;
    }
    [
        "nickserv", "chanserv", "hostserv", "operserv", "memoserv", "global", "cableguy",
    ]
    .iter()
    .any(|svc| sender.eq_ignore_ascii_case(svc))
}

fn parse_irc_prefix_nick(line: &str) -> Option<&str> {
    let rest = line.strip_prefix(':')?;
    let prefix = rest.split_whitespace().next()?;
    Some(prefix.split('!').next().unwrap_or(prefix))
}

fn parse_irc_notice(line: &str) -> Option<(String, String, String)> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let rest = trimmed.strip_prefix(':')?;
    let (prefix, after_prefix) = rest.split_once(' ')?;
    let nick = prefix.split('!').next()?.to_string();
    let after_cmd = after_prefix.strip_prefix("NOTICE ")?;
    let (target, msg) = after_cmd.split_once(" :")?;
    Some((nick, target.to_string(), msg.to_string()))
}

fn redact_irc_line(line: &str, net: &IrcNetworkConfig) -> String {
    let mut out = line.to_string();
    for secret in [
        net.nickserv_password.as_ref().map(|s| s.expose_secret()),
        net.sasl_password.as_ref().map(|s| s.expose_secret()),
        net.invite_command.as_ref().map(|s| s.expose_secret()),
    ]
    .into_iter()
    .flatten()
    {
        let s = secret.trim();
        if !s.is_empty() {
            out = out.replace(s, "[REDACTED]");
        }
    }
    out
}

fn parse_btn_announce(tracker: &str, clean: &str) -> Option<IrcAnnounce> {
    if clean.trim().is_empty() || is_non_release_irc_message(clean) {
        return None;
    }
    let tid = extract_btn_torrent_id(clean)?;
    let download_url = format!("irc://btn/torrent/{tid}");
    let is_freeleech = true; // Verified BTN torrent release (BTN is ratio-less / freeleech)
    let size_bytes = parse_size_to_bytes(clean);

    // Pick the release-title segment from BTN's pipe-delimited announce line.
    static SXXEXX_RE: OnceLock<Regex> = OnceLock::new();
    let sxe_re = SXXEXX_RE.get_or_init(|| Regex::new(r"(?i)\bS\d{1,3}E\d{1,3}\b").unwrap());
    let parts: Vec<&str> = clean
        .split('|')
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && !s.starts_with("http://")
                && !s.starts_with("https://")
                && !s.chars().all(|c| c.is_ascii_digit())
        })
        .collect();

    let title = parts
        .iter()
        .find(|p| p.contains('.') && sxe_re.is_match(p))
        .map(|s| (*s).to_string())
        .or_else(|| {
            parts
                .iter()
                .find(|p| !p.contains(" / ") && p.contains('.') && p.len() > 16)
                .map(|s| (*s).to_string())
        })
        .or_else(|| {
            if let Some(show) = parts.first() {
                if let Some(ep) = parts.iter().find(|p| sxe_re.is_match(p)) {
                    Some(format!("{show} {ep}"))
                } else {
                    Some((*show).to_string())
                }
            } else {
                None
            }
        })
        .unwrap_or_else(|| clean.trim().to_string());

    if title.is_empty() {
        return None;
    }

    let mut metadata = BtnAnnounceMetadata::default();
    enrich_btn_metadata(&mut metadata, clean);

    Some(IrcAnnounce {
        tracker: tracker.to_string(),
        title,
        download_url,
        size_bytes,
        is_freeleech,
        metadata: Some(metadata),
    })
}

fn parse_ptp_announce(tracker: &str, clean: &str) -> Option<IrcAnnounce> {
    if clean.trim().is_empty() || is_non_release_irc_message(clean) {
        return None;
    }
    static FL_RE: OnceLock<Regex> = OnceLock::new();
    static URL_RE: OnceLock<Regex> = OnceLock::new();
    let fl_re = FL_RE.get_or_init(|| Regex::new(r"(?i)\b(fl|freeleech)\b").unwrap());
    let url_re = URL_RE.get_or_init(|| Regex::new(r"https?://\S+").unwrap());

    let valid_url = extract_valid_torrent_url(clean);
    if url_re.is_match(clean) && valid_url.is_none() {
        return None;
    }
    let tid = extract_torrent_id(clean);
    let download_url = match (tid, valid_url) {
        (Some(ref id), _) => format!("irc://ptp/torrent/{id}"),
        (None, Some(url)) => url,
        (None, None) => return None,
    };
    let size_bytes = parse_size_to_bytes(clean);
    let is_freeleech = fl_re.is_match(clean);

    let stripped = url_re.replace_all(clean, " ");
    let title = stripped
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_matches(['-', '|', ':', '/'])
        .trim()
        .to_string();
    if title.is_empty() {
        return None;
    }

    let mut metadata = BtnAnnounceMetadata::default();
    enrich_btn_metadata(&mut metadata, clean);

    Some(IrcAnnounce {
        tracker: tracker.to_string(),
        title,
        download_url,
        size_bytes,
        is_freeleech,
        metadata: Some(metadata),
    })
}

/// Dispatch announce parsing according to `IrcNetworkConfig::tracker_preset`
/// (`"btn"`, `"ptp"`, or `"generic"`). Strips mIRC color codes before parsing.
pub fn parse_announce_for_network(net: &IrcNetworkConfig, raw_body: &str) -> Option<IrcAnnounce> {
    let clean = strip_irc_formatting(raw_body);
    if is_non_release_irc_message(&clean) {
        return None;
    }
    if net.announce_regex.is_some() {
        return parse_announce_body(&net.name, &clean, net.announce_regex.as_deref());
    }
    let preset = net
        .tracker_preset
        .as_deref()
        .unwrap_or("generic")
        .trim()
        .to_ascii_lowercase();
    match preset.as_str() {
        "btn" => parse_btn_announce(&net.name, &clean),
        "ptp" => parse_ptp_announce(&net.name, &clean),
        _ => parse_announce_body(&net.name, &clean, None),
    }
}

/// Parse an IRC announce message body into an `IrcAnnounce`.
/// When `custom_regex` is provided, uses named capture groups `title`, `url`,
/// and optional `size` and `fl`.
pub fn parse_announce_body(
    tracker: &str,
    body: &str,
    custom_regex: Option<&str>,
) -> Option<IrcAnnounce> {
    let clean = strip_irc_formatting(body);
    if clean.trim().is_empty() || is_non_release_irc_message(&clean) {
        return None;
    }
    if let Some(pat) = custom_regex {
        let re = Regex::new(pat).ok()?;
        let caps = re.captures(&clean)?;
        let title = caps.name("title")?.as_str().trim().to_string();
        if title.is_empty() {
            return None;
        }
        let download_url = caps
            .name("url")
            .map(|m| m.as_str().trim().to_string())
            .unwrap_or_else(|| format!("irc://{tracker}/announce"));
        if is_non_torrent_url(&download_url.to_ascii_lowercase()) {
            return None;
        }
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
            metadata: None,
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

    let valid_url = extract_valid_torrent_url(&clean);
    if url_re.is_match(&clean) && valid_url.is_none() {
        return None;
    }
    let tid = extract_torrent_id(&clean);
    let download_url = match (valid_url, tid) {
        (Some(url), _) => url,
        (None, Some(id)) => format!("irc://{tracker}/torrent/{id}"),
        (None, None) => return None,
    };
    let size_bytes = parse_size_to_bytes(&clean);
    let is_freeleech = fl_re.is_match(&clean);

    let without_url = url_re.replace(&clean, " ");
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

    let mut metadata = BtnAnnounceMetadata::default();
    enrich_btn_metadata(&mut metadata, &clean);

    Some(IrcAnnounce {
        tracker: tracker.to_string(),
        title,
        download_url,
        size_bytes,
        is_freeleech,
        metadata: Some(metadata),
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
        if !matches_btn_extended_filter(
            announce,
            &BtnExtendedFilter {
                except_uploaders: f.except_uploaders.clone(),
                exclude_foreign: f.exclude_foreign,
                require_dual_audio: f.require_dual_audio,
                fasttorrent_only: f.fasttorrent_only,
                categories: f.categories.clone(),
            },
        ) {
            continue;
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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BtnExtendedFilter {
    pub except_uploaders: Vec<String>,
    pub exclude_foreign: bool,
    pub require_dual_audio: bool,
    pub fasttorrent_only: bool,
    pub categories: Vec<String>,
}

pub fn matches_btn_extended_filter(announce: &IrcAnnounce, filter: &BtnExtendedFilter) -> bool {
    let Some(ref meta) = announce.metadata else {
        return !filter.require_dual_audio
            && !filter.fasttorrent_only
            && filter.categories.is_empty();
    };
    if let Some(ref uploader) = meta.uploader {
        if filter
            .except_uploaders
            .iter()
            .any(|u| u.trim().eq_ignore_ascii_case(uploader.trim()))
        {
            return false;
        }
    }
    if filter.exclude_foreign && meta.foreign {
        return false;
    }
    if filter.require_dual_audio && !meta.dual_audio {
        return false;
    }
    if filter.fasttorrent_only && !meta.fasttorrent {
        return false;
    }
    if !filter.categories.is_empty() {
        let Some(ref cat) = meta.category else {
            return false;
        };
        if !filter
            .categories
            .iter()
            .any(|c| c.trim().eq_ignore_ascii_case(cat.trim()))
        {
            return false;
        }
    }
    true
}

/// Reject sending any IRC `PRIVMSG` to `CableGuy` or containing `IRCKey` (e.g. `ENTER #chan user irckey`).
pub fn is_forbidden_irc_invite(bot: &str, cmd: &str) -> bool {
    let bot_low = bot.trim().to_ascii_lowercase();
    let cmd_low = cmd.trim().to_ascii_lowercase();
    bot_low == "cableguy"
        || cmd_low.contains("cableguy")
        || cmd_low.contains("irckey")
        || cmd_low.contains("irc_key")
        || cmd_low.contains("irc key")
}

/// Never auto-join `#BTN-Support` (BTN rules forbid automated bots/idle lurking in support).
pub fn is_blocked_btn_autojoin_channel(chan: &str) -> bool {
    chan.trim().eq_ignore_ascii_case("#BTN-Support")
}

/// Block outbound IRC messages to `#BTN-Announce` and `#BTN-Support`.
pub fn is_blocked_btn_reply_target(target: &str) -> bool {
    let t = target.trim();
    t.eq_ignore_ascii_case("#BTN-Announce") || t.eq_ignore_ascii_case("#BTN-Support")
}

fn active_irc_nicks() -> &'static Mutex<std::collections::HashSet<(String, String)>> {
    static ACTIVE: OnceLock<Mutex<std::collections::HashSet<(String, String)>>> = OnceLock::new();
    ACTIVE.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

struct IrcNickGuard {
    key: (String, String),
}

impl IrcNickGuard {
    fn acquire(server: &str, port: u16, nick: &str) -> std::result::Result<Self, String> {
        let key = (
            format!("{}:{}", server.trim().to_ascii_lowercase(), port),
            nick.trim().to_ascii_lowercase(),
        );
        let mut guard = active_irc_nicks().lock().unwrap_or_else(|e| e.into_inner());
        if !guard.insert(key.clone()) {
            return Err(format!(
                "single-instance IRC nick lock already held for '{nick}' on {server}:{port} (refusing clone connection)"
            ));
        }
        Ok(Self { key })
    }
}

impl Drop for IrcNickGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = active_irc_nicks().lock() {
            guard.remove(&self.key);
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BtnRssItem {
    pub title: String,
    pub download_url: SecretString,
    pub torrent_id: Option<String>,
    pub series_key: String,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub is_proper_or_repack: bool,
    pub size_bytes: u64,
    pub pub_date: Option<String>,
}

/// BTN RSS Notification feed parser with:
/// - `authkey` rotation circuit breaker (halts auto-grabbing if unexpected `authkey` mutation occurs),
/// - smart `(series_key, season, episode)` dedup permitting `PROPER`/`REPACK`.
#[derive(Debug, Default)]
pub struct BtnRssNotificationFeed {
    pinned_authkey_hash: Option<String>,
    halted_reason: Option<String>,
    seen_episodes: std::collections::HashSet<(String, u32, u32)>,
}

impl BtnRssNotificationFeed {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_halted(&self) -> Option<&str> {
        self.halted_reason.as_deref()
    }

    fn hash_token(token: &str) -> String {
        hex_digest(token.as_bytes())
    }

    fn extract_authkey(url: &str) -> Option<String> {
        let query = url.split('?').nth(1)?;
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k.eq_ignore_ascii_case("authkey") && !v.trim().is_empty() {
                    return Some(v.trim().to_string());
                }
            }
        }
        None
    }

    fn extract_episode_key(title: &str) -> (String, Option<u32>, Option<u32>, bool) {
        static SXXEXX_RE: OnceLock<Regex> = OnceLock::new();
        let re = SXXEXX_RE.get_or_init(|| Regex::new(r"(?i)\bS(\d{1,3})E(\d{1,3})\b").unwrap());
        let low = title.to_ascii_lowercase();
        let is_proper = low.contains("proper") || low.contains("repack");
        if let Some(caps) = re.captures(title) {
            let full_m = caps.get(0).unwrap();
            let prefix = title[..full_m.start()]
                .trim_matches(|c: char| c == '.' || c == '-' || c.is_whitespace())
                .to_ascii_lowercase();
            let season = caps.get(1).and_then(|m| m.as_str().parse::<u32>().ok());
            let episode = caps.get(2).and_then(|m| m.as_str().parse::<u32>().ok());
            return (prefix, season, episode, is_proper);
        }
        (low, None, None, is_proper)
    }

    pub fn parse_and_filter(&mut self, xml: &str) -> Result<Vec<BtnRssItem>> {
        if let Some(ref reason) = self.halted_reason {
            return Err(MonarrError::Policy(reason.clone()));
        }

        let mut reader = Reader::from_str(xml);
        reader.config_mut().trim_text(true);
        let mut buf = Vec::new();
        let mut items = Vec::new();
        let mut in_item = false;
        let mut current_tag = String::new();
        let mut cur_title = String::new();
        let mut cur_link = String::new();
        let mut cur_pub_date = String::new();
        let mut cur_size = 0u64;

        loop {
            match reader.read_event_into(&mut buf) {
                Ok(XmlEvent::Start(ref e)) => {
                    let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                    if tag == "item" {
                        in_item = true;
                        cur_title.clear();
                        cur_link.clear();
                        cur_pub_date.clear();
                        cur_size = 0;
                    } else if in_item {
                        current_tag = tag.clone();
                        if tag == "enclosure" {
                            for attr in e.attributes().flatten() {
                                let k =
                                    String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                                let v = attr
                                    .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                                    .map(|s| s.into_owned())
                                    .unwrap_or_else(|_| {
                                        String::from_utf8_lossy(attr.value.as_ref()).to_string()
                                    });
                                if k == "url" && cur_link.is_empty() {
                                    cur_link = v;
                                } else if k == "length" {
                                    cur_size = v.parse::<u64>().unwrap_or(0);
                                }
                            }
                        }
                    }
                }
                Ok(XmlEvent::Empty(ref e)) => {
                    if in_item {
                        let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                        if tag == "enclosure" {
                            for attr in e.attributes().flatten() {
                                let k =
                                    String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                                let v = attr
                                    .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                                    .map(|s| s.into_owned())
                                    .unwrap_or_else(|_| {
                                        String::from_utf8_lossy(attr.value.as_ref()).to_string()
                                    });
                                if k == "url" && cur_link.is_empty() {
                                    cur_link = v;
                                } else if k == "length" {
                                    cur_size = v.parse::<u64>().unwrap_or(0);
                                }
                            }
                        }
                    }
                }
                Ok(XmlEvent::Text(ref t)) => {
                    if in_item {
                        let txt = t
                            .decode()
                            .map(|s| s.into_owned())
                            .unwrap_or_else(|_| String::from_utf8_lossy(t.as_ref()).to_string());
                        match current_tag.as_str() {
                            "title" => cur_title.push_str(&txt),
                            "link" => cur_link.push_str(&txt),
                            "pubdate" => cur_pub_date.push_str(&txt),
                            _ => {}
                        }
                    }
                }
                Ok(XmlEvent::GeneralRef(ref g)) => {
                    if in_item {
                        let entity = g.decode().map(|s| s.into_owned()).unwrap_or_default();
                        let ch = match entity.as_str() {
                            "amp" => "&",
                            "lt" => "<",
                            "gt" => ">",
                            "quot" => "\"",
                            "apos" => "'",
                            _ => "",
                        };
                        match current_tag.as_str() {
                            "title" => cur_title.push_str(ch),
                            "link" => cur_link.push_str(ch),
                            _ => {}
                        }
                    }
                }
                Ok(XmlEvent::End(ref e)) => {
                    let tag = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                    if tag == "item" && in_item {
                        in_item = false;
                        if let Some(ak) = Self::extract_authkey(&cur_link) {
                            let h = Self::hash_token(&ak);
                            match &self.pinned_authkey_hash {
                                None => self.pinned_authkey_hash = Some(h),
                                Some(prev) if prev != &h => {
                                    let reason = "BTN RSS authkey rotation detected; halting RSS auto-grabber until feed credentials are verified".to_string();
                                    self.halted_reason = Some(reason.clone());
                                    return Err(MonarrError::Policy(reason));
                                }
                                _ => {}
                            }
                        }
                        let (series_key, season, episode, is_proper_or_repack) =
                            Self::extract_episode_key(&cur_title);
                        let allow = match (season, episode) {
                            (Some(s), Some(ep)) => {
                                let key = (series_key.clone(), s, ep);
                                if self.seen_episodes.contains(&key) && !is_proper_or_repack {
                                    false
                                } else {
                                    self.seen_episodes.insert(key);
                                    true
                                }
                            }
                            _ => true,
                        };
                        if allow && !cur_title.trim().is_empty() && !cur_link.trim().is_empty() {
                            items.push(BtnRssItem {
                                title: cur_title.trim().to_string(),
                                torrent_id: extract_torrent_id(&cur_link),
                                download_url: SecretString::new(cur_link.trim().to_string()),
                                series_key,
                                season,
                                episode,
                                is_proper_or_repack,
                                size_bytes: cur_size,
                                pub_date: if cur_pub_date.trim().is_empty() {
                                    None
                                } else {
                                    Some(cur_pub_date.trim().to_string())
                                },
                            });
                        }
                    }
                    current_tag.clear();
                }
                Ok(XmlEvent::Eof) => break,
                Err(e) => {
                    return Err(MonarrError::Parse(format!("BTN RSS XML parse error: {e}")));
                }
                _ => {}
            }
            buf.clear();
        }
        Ok(items)
    }
}

fn hex_digest(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(digest.len() * 2);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

type RecentAuthorizedSends = Arc<Mutex<VecDeque<(DateTime<Utc>, String, String, String)>>>;

#[derive(Clone)]
pub struct RacerEngine {
    cfg: RacerConfig,
    filters: Arc<std::sync::RwLock<Vec<RacerFilterConfig>>>,
    events: EventBus,
    grab_history: Arc<Mutex<HashMap<String, VecDeque<DateTime<Utc>>>>>,
    invite_history: Arc<Mutex<HashMap<String, VecDeque<DateTime<Utc>>>>>,
    mention_history: Arc<Mutex<HashMap<String, VecDeque<DateTime<Utc>>>>>,
    outbound_txs:
        Arc<Mutex<HashMap<String, tokio::sync::mpsc::UnboundedSender<AuthorizedIrcOutbound>>>>,
    telemetry: Arc<Mutex<HashMap<String, NetworkTelemetry>>>,
    recent_announces: Arc<Mutex<VecDeque<ObservedAnnounce>>>,
    kill_switched: Arc<AtomicBool>,
    kill_switch_reason: Arc<Mutex<Option<String>>>,
    network_kill_switches: Arc<Mutex<HashMap<String, String>>>,
    disconnect_notify: Arc<Notify>,
    outbound_audit: Arc<Mutex<VecDeque<OutboundAuditEntry>>>,
    outbound_messages_sent: Arc<AtomicU64>,
    recent_authorized_sends: RecentAuthorizedSends,
    channel_transcripts: Arc<Mutex<HashMap<String, VecDeque<ChannelTranscriptLine>>>>,
}

impl RacerEngine {
    pub fn new(cfg: RacerConfig, events: EventBus) -> Self {
        let mut init_tel = HashMap::new();
        for net in &cfg.irc_networks {
            init_tel.insert(
                net.name.clone(),
                NetworkTelemetry {
                    connected: false,
                    tracker_preset: net
                        .tracker_preset
                        .clone()
                        .unwrap_or_else(|| "generic".into()),
                    server: net.server.clone(),
                    port: net.port,
                    nick: net.nick.clone(),
                    join_on_invite_only: net.join_on_invite_only,
                    configured_channels: net.channels.clone(),
                    ..Default::default()
                },
            );
        }
        let init_filters = cfg.filters.clone();
        Self {
            cfg,
            filters: Arc::new(std::sync::RwLock::new(init_filters)),
            events,
            grab_history: Arc::new(Mutex::new(HashMap::new())),
            invite_history: Arc::new(Mutex::new(HashMap::new())),
            mention_history: Arc::new(Mutex::new(HashMap::new())),
            outbound_txs: Arc::new(Mutex::new(HashMap::new())),
            telemetry: Arc::new(Mutex::new(init_tel)),
            recent_announces: Arc::new(Mutex::new(VecDeque::with_capacity(RECENT_ANNOUNCE_CAP))),
            kill_switched: Arc::new(AtomicBool::new(false)),
            kill_switch_reason: Arc::new(Mutex::new(None)),
            network_kill_switches: Arc::new(Mutex::new(HashMap::new())),
            disconnect_notify: Arc::new(Notify::new()),
            outbound_audit: Arc::new(Mutex::new(VecDeque::with_capacity(OUTBOUND_AUDIT_CAP))),
            outbound_messages_sent: Arc::new(AtomicU64::new(0)),
            recent_authorized_sends: Arc::new(Mutex::new(VecDeque::new())),
            channel_transcripts: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn is_kill_switched(&self) -> bool {
        self.kill_switched.load(Ordering::SeqCst)
    }

    pub fn is_network_kill_switched(&self, network: &str) -> bool {
        let key = network.to_ascii_lowercase();
        self.network_kill_switches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&key)
    }

    fn network_kill_switch_reason(&self, network: &str) -> Option<String> {
        let key = network.to_ascii_lowercase();
        self.network_kill_switches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .cloned()
    }

    /// Scopes an outbound-proof violation or policy disconnect strictly to `network`
    /// without tripping the global `kill_switched` circuit across all other IRC networks.
    pub fn trigger_network_disconnect(&self, network: &str, reason: impl Into<String>) {
        let reason_str = reason.into();
        error!(
            network = %network,
            reason = %reason_str,
            "PER-NETWORK IRC KILL-SWITCH TRIGGERED: disconnecting network immediately"
        );
        {
            let mut nks = self
                .network_kill_switches
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            nks.entry(network.to_ascii_lowercase())
                .or_insert_with(|| reason_str.clone());
        }
        {
            let mut txs = self.outbound_txs.lock().unwrap_or_else(|e| e.into_inner());
            txs.retain(|k, _| !k.eq_ignore_ascii_case(network));
        }
        {
            let mut tel = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(t) = tel.get_mut(network) {
                t.connected = false;
                t.joined_channels.clear();
                t.last_error = Some(reason_str.clone());
            }
        }
        self.record_channel_line(
            network,
            "#kill-switch",
            ChannelTranscriptLine {
                at: Utc::now(),
                kind: "kill_switch".to_string(),
                sender: "GUARD".to_string(),
                text: reason_str,
                is_self: false,
                authorized_email_uid: None,
            },
        );
        self.disconnect_notify.notify_waiters();
    }

    pub fn set_filters(&self, filters: Vec<RacerFilterConfig>) {
        if let Ok(mut guard) = self.filters.write() {
            *guard = filters;
        }
    }

    pub fn current_filters(&self) -> Vec<RacerFilterConfig> {
        self.filters
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    /// Immediately trips the emergency IRC kill-switch and notifies all active IRC connections to disconnect.
    pub fn trigger_emergency_disconnect(&self, network: &str, reason: impl Into<String>) {
        let reason_str = reason.into();
        error!(
            network = %network,
            reason = %reason_str,
            "EMERGENCY IRC KILL-SWITCH TRIGGERED: disconnecting immediately"
        );
        self.kill_switched.store(true, Ordering::SeqCst);
        {
            let mut ks = self
                .kill_switch_reason
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if ks.is_none() {
                *ks = Some(reason_str.clone());
            }
        }
        {
            let mut txs = self.outbound_txs.lock().unwrap_or_else(|e| e.into_inner());
            txs.clear();
        }
        {
            let mut tel = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(t) = tel.get_mut(network) {
                t.connected = false;
                t.joined_channels.clear();
                t.last_error = Some(reason_str.clone());
            }
        }
        self.record_channel_line(
            network,
            "#kill-switch",
            ChannelTranscriptLine {
                at: Utc::now(),
                kind: "kill_switch".to_string(),
                sender: "GUARD".to_string(),
                text: reason_str,
                is_self: false,
                authorized_email_uid: None,
            },
        );
        self.disconnect_notify.notify_waiters();
    }

    fn record_channel_line(&self, network: &str, channel: &str, line: ChannelTranscriptLine) {
        let key = format!(
            "{}:{}",
            network.to_ascii_lowercase(),
            channel.to_ascii_lowercase()
        );
        let mut guard = self
            .channel_transcripts
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let buf = guard
            .entry(key)
            .or_insert_with(|| VecDeque::with_capacity(CHANNEL_TRANSCRIPT_CAP));
        while buf.len() >= CHANNEL_TRANSCRIPT_CAP {
            buf.pop_front();
        }
        buf.push_back(line);
    }

    fn record_authorized_send(&self, network: &str, out: &AuthorizedIrcOutbound) {
        let now = Utc::now();
        let cutoff = now - ChronoDuration::seconds(60);
        {
            let mut guard = self
                .recent_authorized_sends
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            while guard.front().is_some_and(|(at, _, _, _)| *at < cutoff) {
                guard.pop_front();
            }
            guard.push_back((
                now,
                network.to_ascii_lowercase(),
                out.target.to_ascii_lowercase(),
                out.line.trim().to_string(),
            ));
        }
        self.outbound_messages_sent.fetch_add(1, Ordering::Relaxed);
        {
            let mut audit = self
                .outbound_audit
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            while audit.len() >= OUTBOUND_AUDIT_CAP {
                audit.pop_front();
            }
            audit.push_back(OutboundAuditEntry {
                at: now,
                network: network.to_string(),
                target: out.target.clone(),
                email_uid: out.proof.email_uid,
                thread_id: out.proof.thread_id.clone(),
                sender_email: out.proof.sender_email.clone(),
                preview: out.line.chars().take(120).collect(),
            });
        }
    }

    fn was_recently_authorized(&self, network: &str, target: &str, text: &str) -> bool {
        let cutoff = Utc::now() - ChronoDuration::seconds(60);
        let net_low = network.to_ascii_lowercase();
        let target_low = target.to_ascii_lowercase();
        let trimmed = text.trim();
        let guard = self
            .recent_authorized_sends
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.iter().any(|(at, n, t, line)| {
            *at >= cutoff && *n == net_low && *t == target_low && line == trimmed
        })
    }

    pub fn publish_irc_mention(
        &self,
        network: &str,
        channel: &str,
        sender: &str,
        is_direct_message: bool,
        message: String,
        context_lines: Vec<String>,
    ) -> bool {
        let now = Utc::now();
        let cutoff = now - ChronoDuration::minutes(10);
        {
            let mut guard = self
                .mention_history
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let q = guard.entry(network.to_string()).or_default();
            while q.front().is_some_and(|t| *t < cutoff) {
                q.pop_front();
            }
            if q.len() >= 10 {
                warn!(network = %network, "IRC mention/DM alert rate limit reached (10/10m); suppressing notification");
                return false;
            }
            q.push_back(now);
        }

        let truncated_msg: String = message.chars().take(500).collect();
        let tail_ctx: Vec<String> = context_lines
            .into_iter()
            .rev()
            .take(50)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();

        info!(
            network = %network,
            channel = %channel,
            sender = %sender,
            is_dm = is_direct_message,
            context_count = tail_ctx.len(),
            "IRC mention/DM detected; publishing notification event"
        );
        self.events.publish(MonarrEvent::IrcMentioned {
            network: network.to_string(),
            channel: channel.to_string(),
            sender: sender.to_string(),
            is_direct_message,
            message: truncated_msg,
            context_lines: tail_ctx,
            at: now,
        });
        true
    }

    pub fn send_irc_reply(
        &self,
        network: &str,
        target: &str,
        lines: Vec<String>,
        blocked_channels: &[String],
        proof: EmailBridgeReplyProof,
    ) -> std::result::Result<usize, String> {
        if self.is_kill_switched() || self.is_network_kill_switched(network) {
            return Err(
                "IRC emergency kill-switch is active for this network; outbound replies disabled"
                    .to_string(),
            );
        }
        if proof.email_uid == 0
            || proof.thread_id.trim().is_empty()
            || proof.sender_email.trim().is_empty()
        {
            self.trigger_network_disconnect(
                network,
                "attempted outbound IRC reply without verified email-bridge proof",
            );
            return Err(
                "outbound IRC reply rejected: missing verified email-bridge proof (network disconnected)"
                    .to_string(),
            );
        }
        let clean_target = target.trim();
        if clean_target.is_empty()
            || clean_target
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err("invalid IRC reply target".to_string());
        }
        if is_blocked_btn_reply_target(clean_target)
            || blocked_channels
                .iter()
                .any(|b| b.trim().eq_ignore_ascii_case(clean_target))
        {
            return Err(format!(
                "outbound IRC replies to '{clean_target}' are blocked by policy"
            ));
        }

        let mut sanitized = Vec::new();
        for raw in lines {
            let cleaned: String = raw
                .chars()
                .filter(|c| !matches!(*c, '\r' | '\n' | '\0' | '\x01'))
                .collect::<String>()
                .trim()
                .to_string();
            if cleaned.is_empty() {
                continue;
            }
            if cleaned.starts_with('/') {
                return Err("slash IRC commands are rejected for safety".to_string());
            }
            let capped: String = cleaned.chars().take(380).collect();
            sanitized.push(capped);
        }
        if sanitized.is_empty() {
            return Err("reply contained no non-empty text lines".to_string());
        }

        let tx = {
            let guard = self.outbound_txs.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(network))
                .map(|(_, tx)| tx.clone())
        }
        .ok_or_else(|| format!("IRC network '{network}' is not currently connected"))?;

        let mut queued = 0usize;
        for line in sanitized {
            tx.send(AuthorizedIrcOutbound {
                target: clean_target.to_string(),
                line,
                proof: proof.clone(),
            })
            .map_err(|_| format!("IRC outbound queue closed for '{network}'"))?;
            queued += 1;
        }
        Ok(queued)
    }

    pub fn status_snapshot(&self) -> Value {
        let networks: Vec<NetworkTelemetry> = {
            let inv = self
                .invite_history
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let cutoff = Utc::now() - ChronoDuration::hours(1);
            let tel = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            let mut list: Vec<NetworkTelemetry> = tel
                .iter()
                .map(|(name, t)| {
                    let mut copy = t.clone();
                    copy.invites_sent_last_hour = inv
                        .get(name)
                        .map(|q| q.iter().filter(|ts| **ts >= cutoff).count())
                        .unwrap_or(0);
                    copy
                })
                .collect();
            list.sort_by(|a, b| a.server.cmp(&b.server));
            list
        };
        let recent: Vec<ObservedAnnounce> = {
            let rec = self
                .recent_announces
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            rec.iter()
                .rev()
                .cloned()
                .map(|mut ann| {
                    ann.download_url = redact_url_secrets(&ann.download_url);
                    ann
                })
                .collect()
        };
        let kill_switch_reason = self
            .kill_switch_reason
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let outbound_audit: Vec<OutboundAuditEntry> = {
            let audit = self
                .outbound_audit
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            audit.iter().rev().cloned().collect()
        };
        let channel_transcripts: BTreeMap<String, Vec<ChannelTranscriptLine>> = {
            let guard = self
                .channel_transcripts
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard
                .iter()
                .map(|(k, v)| (k.clone(), v.iter().cloned().collect()))
                .collect()
        };
        let network_kill_switches: BTreeMap<String, String> = {
            let guard = self
                .network_kill_switches
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
        };
        json!({
            "listen_only": self.cfg.listen_only,
            "kill_switched": self.is_kill_switched(),
            "kill_switch_reason": kill_switch_reason,
            "network_kill_switches": network_kill_switches,
            "outbound_messages_sent": self.outbound_messages_sent.load(Ordering::Relaxed),
            "outbound_audit": outbound_audit,
            "networks": networks,
            "recent_announces": recent,
            "channel_transcripts": channel_transcripts,
            "filter_count": self.current_filters().len(),
        })
    }

    fn allow_invite(&self, network_name: &str, max_per_hour: u32) -> bool {
        if max_per_hour == 0 {
            return false;
        }
        let now = Utc::now();
        let cutoff = now - ChronoDuration::hours(1);
        let mut guard = self
            .invite_history
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let q = guard.entry(network_name.to_string()).or_default();
        while q.front().is_some_and(|t| *t < cutoff) {
            q.pop_front();
        }
        if q.len() >= max_per_hour as usize {
            return false;
        }
        q.push_back(now);
        true
    }

    fn record_observation(&self, network_name: &str, ann: &IrcAnnounce) {
        let now = Utc::now();
        {
            let mut tel = self.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(t) = tel.get_mut(network_name) {
                t.announces_seen += 1;
                t.last_announce_at = Some(now);
            }
        }
        {
            let mut rec = self
                .recent_announces
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            while rec.len() >= RECENT_ANNOUNCE_CAP {
                rec.pop_front();
            }
            rec.push_back(ObservedAnnounce {
                tracker: ann.tracker.clone(),
                title: ann.title.clone(),
                download_url: ann.download_url.clone(),
                size_bytes: ann.size_bytes,
                is_freeleech: ann.is_freeleech,
                at: now,
            });
        }
    }

    pub fn process_announce(&self, announce: IrcAnnounce) -> Option<FilterMatch> {
        self.record_observation(&announce.tracker, &announce);

        if self.cfg.listen_only {
            self.events.publish(MonarrEvent::ReleaseAnnounced {
                source: "racer:listen_only".to_string(),
                tracker: announce.tracker,
                title: announce.title,
                download_url: announce.download_url,
                size_bytes: announce.size_bytes,
                is_freeleech: announce.is_freeleech,
                announce_id: None,
                filter_id: None,
                target_catalog: None,
                category_override: None,
                at: Utc::now(),
            });
            return None;
        }

        let active_filters = self.current_filters();
        if active_filters.is_empty() {
            self.events.publish(MonarrEvent::ReleaseAnnounced {
                source: "racer:catalog".to_string(),
                tracker: announce.tracker,
                title: announce.title,
                download_url: announce.download_url,
                size_bytes: announce.size_bytes,
                is_freeleech: announce.is_freeleech,
                announce_id: None,
                filter_id: None,
                target_catalog: None,
                category_override: None,
                at: Utc::now(),
            });
            return Some(FilterMatch {
                filter_name: "catalog".to_string(),
                delay_secs: 0,
                category: None,
            });
        }

        let (matched, rule) = {
            let (m, r) = evaluate_filters_with_rule(&announce, &active_filters)?;
            (m, r.clone())
        };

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

        let source = format!("racer:{}", matched.filter_name);
        let filter_id = Some(matched.filter_name.clone());
        let category_override = matched.category.clone();
        if matched.delay_secs > 0 {
            let eng = self.clone();
            let delay = Duration::from_secs(matched.delay_secs);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    tokio::time::sleep(delay).await;
                    if !eng.is_kill_switched() {
                        eng.events.publish(MonarrEvent::ReleaseAnnounced {
                            source,
                            tracker: announce.tracker,
                            title: announce.title,
                            download_url: announce.download_url,
                            size_bytes: announce.size_bytes,
                            is_freeleech: announce.is_freeleech,
                            announce_id: None,
                            filter_id,
                            target_catalog: None,
                            category_override,
                            at: Utc::now(),
                        });
                    }
                });
            }
        } else {
            self.events.publish(MonarrEvent::ReleaseAnnounced {
                source,
                tracker: announce.tracker,
                title: announce.title,
                download_url: announce.download_url,
                size_bytes: announce.size_bytes,
                is_freeleech: announce.is_freeleech,
                announce_id: None,
                filter_id,
                target_catalog: None,
                category_override,
                at: Utc::now(),
            });
        }
        Some(matched)
    }
}

fn jittered_backoff(secs: u64) -> Duration {
    use std::sync::atomic::AtomicU64;
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let base_ms = secs.saturating_mul(1000).max(100);
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0)
        ^ COUNTER
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let permille = (n % 501) as i64 - 250;
    let jittered_ms = ((base_ms as i128 * (1000 + permille as i128)) / 1000).max(100) as u64;
    Duration::from_millis(jittered_ms)
}

const IRC_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const IRC_PING_INTERVAL: Duration = Duration::from_secs(60);
const IRC_READ_IDLE_TIMEOUT: Duration = Duration::from_secs(180);

async fn run_irc_network(net: IrcNetworkConfig, engine: RacerEngine, cancel: CancellationToken) {
    let base_delay = net.reconnect_delay_secs.max(1);
    let max_delay = net.max_reconnect_delay_secs.max(base_delay);
    let mut current_delay = base_delay;

    loop {
        if cancel.is_cancelled()
            || engine.is_kill_switched()
            || engine.is_network_kill_switched(&net.name)
        {
            break;
        }
        let started = Instant::now();
        let outcome = connect_and_run_irc(&net, &engine, &cancel).await;
        {
            let mut tel = engine.telemetry.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(t) = tel.get_mut(&net.name) {
                t.connected = false;
                t.joined_channels.clear();
                t.reconnect_count += 1;
                t.last_error = outcome.as_ref().err().cloned();
            }
        }
        if cancel.is_cancelled()
            || engine.is_kill_switched()
            || engine.is_network_kill_switched(&net.name)
        {
            break;
        }
        if started.elapsed() >= Duration::from_secs(300) {
            current_delay = base_delay;
        } else {
            current_delay = (current_delay.saturating_mul(2)).min(max_delay);
        }
        let wait = jittered_backoff(current_delay);
        if let Err(e) = outcome {
            warn!(
                network = %net.name,
                server = %net.server,
                backoff_secs = wait.as_secs_f64(),
                error = %e,
                "IRC connection closed; waiting before reconnect"
            );
        } else {
            debug!(
                network = %net.name,
                backoff_secs = wait.as_secs_f64(),
                "IRC stream ended; waiting before reconnect"
            );
        }
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

async fn connect_and_run_irc(
    net: &IrcNetworkConfig,
    engine: &RacerEngine,
    cancel: &CancellationToken,
) -> std::result::Result<(), String> {
    let _nick_guard = IrcNickGuard::acquire(&net.server, net.port, &net.nick)?;
    let tcp = tokio::time::timeout(
        IRC_CONNECT_TIMEOUT,
        TcpStream::connect((net.server.as_str(), net.port)),
    )
    .await
    .map_err(|_| format!("tcp connect timed out after {}s", IRC_CONNECT_TIMEOUT.as_secs()))?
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
        let tls_stream = tokio::time::timeout(
            IRC_CONNECT_TIMEOUT,
            connector.connect(server_name, tcp),
        )
        .await
        .map_err(|_| format!("tls handshake timed out after {}s", IRC_CONNECT_TIMEOUT.as_secs()))?
        .map_err(|e| format!("tls handshake failed: {e}"))?;
        handle_irc_io(tls_stream, net, engine, cancel).await
    } else {
        handle_irc_io(tcp, net, engine, cancel).await
    }
}

/// Strict listen-only IRC session handler (with optional authenticated user email-reply routing).
/// Unsolicited outbound frames are strictly limited to: SASL auth, NICK/USER, optional single
/// NickServ IDENTIFY, optional rate-capped invite-bot request, deduplicated JOIN, PONG, and QUIT.
/// Never emits unsolicited channel PRIVMSG/NOTICE, WHO/WHOIS/NAMES/LIST, or CTCP replies.
async fn handle_irc_io<S>(
    stream: S,
    net: &IrcNetworkConfig,
    engine: &RacerEngine,
    cancel: &CancellationToken,
) -> std::result::Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (tx_out, mut rx_out) = tokio::sync::mpsc::unbounded_channel::<AuthorizedIrcOutbound>();
    {
        let mut guard = engine
            .outbound_txs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.insert(net.name.clone(), tx_out);
    }

    let result = handle_irc_io_inner(stream, net, engine, cancel, &mut rx_out).await;

    {
        let mut guard = engine
            .outbound_txs
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.remove(&net.name);
    }
    result
}

const MAX_CHANNEL_HISTORY_KEYS: usize = 256;
const MAX_CHANNEL_HISTORY_LINES: usize = 50;

#[derive(Debug, Default)]
struct ChannelHistoryRing {
    entries: HashMap<String, VecDeque<String>>,
    order: VecDeque<String>,
}

impl ChannelHistoryRing {
    fn push(&mut self, key: String, line: String) {
        if !self.entries.contains_key(&key) {
            while self.entries.len() >= MAX_CHANNEL_HISTORY_KEYS {
                if let Some(oldest) = self.order.pop_front() {
                    self.entries.remove(&oldest);
                } else {
                    break;
                }
            }
            self.order.push_back(key.clone());
        }
        let buf = self.entries.entry(key).or_default();
        while buf.len() >= MAX_CHANNEL_HISTORY_LINES {
            buf.pop_front();
        }
        buf.push_back(line);
    }

    fn snapshot(&self, key: &str) -> Vec<String> {
        self.entries
            .get(key)
            .map(|q| q.iter().cloned().collect())
            .unwrap_or_default()
    }
}

fn has_irc_control_chars(val: &str) -> bool {
    val.chars().any(|c| c == '\r' || c == '\n' || c == '\0')
}

fn sanitize_irc_field(val: &str) -> String {
    val.chars()
        .filter(|&c| c != '\r' && c != '\n' && c != '\0')
        .collect()
}

async fn write_irc_line<W: AsyncWrite + Unpin>(
    write_half: &mut W,
    raw_cmd: &str,
) -> std::result::Result<(), String> {
    let clean = sanitize_irc_field(raw_cmd);
    if clean.is_empty() {
        return Ok(());
    }
    let wire = format!("{clean}\r\n");
    write_half
        .write_all(wire.as_bytes())
        .await
        .map_err(|e| e.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SaslState {
    NotUsed,
    Requested,
    AwaitingPlus,
    AwaitingOutcome,
    Completed,
}

fn parse_cap_subcommand<'a>(tokens: &'a [&'a str]) -> Option<(&'a str, Vec<&'a str>)> {
    let cap_idx = if tokens.first().copied() == Some("CAP") {
        0
    } else if tokens.get(1).copied() == Some("CAP") {
        1
    } else {
        return None;
    };
    let subcmd = tokens.get(cap_idx + 2).copied()?;
    let caps: Vec<&str> = tokens
        .iter()
        .skip(cap_idx + 3)
        .map(|s| s.trim_start_matches(':'))
        .collect();
    Some((subcmd, caps))
}

async fn handle_irc_io_inner<S>(
    stream: S,
    net: &IrcNetworkConfig,
    engine: &RacerEngine,
    cancel: &CancellationToken,
    rx_out: &mut tokio::sync::mpsc::UnboundedReceiver<AuthorizedIrcOutbound>,
) -> std::result::Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    if has_irc_control_chars(&net.nick) || net.nick.trim().is_empty() {
        return Err("invalid IRC nick (empty or contains control characters)".to_string());
    }
    let safe_nick = sanitize_irc_field(net.nick.trim());

    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut lines = BufReader::new(read_half).lines();

    let use_sasl = net.sasl_username.is_some() && net.sasl_password.is_some();
    let mut sasl_state = if use_sasl {
        write_irc_line(&mut write_half, "CAP REQ :sasl").await?;
        SaslState::Requested
    } else {
        SaslState::NotUsed
    };
    write_irc_line(&mut write_half, &format!("NICK {safe_nick}")).await?;
    write_irc_line(&mut write_half, &format!("USER {safe_nick} 0 * :{safe_nick}")).await?;
    write_half.flush().await.map_err(|e| e.to_string())?;

    let mut welcomed = false;
    let mut join_sent: BTreeSet<String> = BTreeSet::new();
    let mut pending_join_at: Option<tokio::time::Instant> = None;
    let mut next_outbound_at: Option<tokio::time::Instant> = None;
    let mut last_rx = tokio::time::Instant::now();
    let mut ping_sent_at: Option<tokio::time::Instant> = None;
    let mut assembler = BtnMultiLineAssembler::new();
    let mut channel_history = ChannelHistoryRing::default();

    loop {
        if engine.is_kill_switched() || engine.is_network_kill_switched(&net.name) {
            let _ = write_half.write_all(b"QUIT\r\n").await;
            let _ = write_half.flush().await;
            let reason = engine
                .network_kill_switch_reason(&net.name)
                .unwrap_or_else(|| "IRC emergency kill-switch triggered".to_string());
            return Err(reason);
        }
        let keepalive_deadline = if ping_sent_at.is_none() {
            last_rx + IRC_PING_INTERVAL
        } else {
            last_rx + IRC_READ_IDLE_TIMEOUT
        };
        let line_opt = tokio::select! {
            _ = cancel.cancelled() => {
                let _ = write_half.write_all(b"QUIT\r\n").await;
                let _ = write_half.flush().await;
                return Ok(());
            }
            _ = engine.disconnect_notify.notified() => {
                if !engine.is_kill_switched() && !engine.is_network_kill_switched(&net.name) {
                    continue;
                }
                let _ = write_half
                    .write_all(b"QUIT\r\n")
                    .await;
                let _ = write_half.flush().await;
                let reason = if let Some(net_reason) = engine.network_kill_switch_reason(&net.name) {
                    net_reason
                } else {
                    engine
                        .kill_switch_reason
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone()
                        .unwrap_or_else(|| "IRC emergency kill-switch triggered".to_string())
                };
                return Err(reason);
            }
            _ = async {
                match pending_join_at {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                pending_join_at = None;
                if !matches!(sasl_state, SaslState::NotUsed | SaslState::Completed) {
                    continue;
                }
                let already_joined: BTreeSet<String> = {
                    let tel = engine.telemetry.lock().unwrap_or_else(|e| e.into_inner());
                    tel.get(&net.name)
                        .map(|t| t.joined_channels.iter().map(|c| c.to_ascii_lowercase()).collect())
                        .unwrap_or_default()
                };
                let mut wrote_any = false;
                for chan in &net.channels {
                    if has_irc_control_chars(chan) || chan.trim().is_empty() {
                        warn!(network = %net.name, "refusing to JOIN invalid IRC channel containing control chars");
                        continue;
                    }
                    if is_blocked_btn_autojoin_channel(chan) {
                        warn!(network = %net.name, channel = %chan, "refusing to auto-join #BTN-Support (BTN policy forbids idle/bot presence)");
                        continue;
                    }
                    let safe_chan = sanitize_irc_field(chan.trim());
                    let key = safe_chan.to_ascii_lowercase();
                    if !already_joined.contains(&key) && join_sent.insert(key) {
                        write_irc_line(&mut write_half, &format!("JOIN {safe_chan}")).await?;
                        wrote_any = true;
                        info!(network = %net.name, channel = %safe_chan, "sent single delayed IRC JOIN");
                    }
                }
                if wrote_any {
                    write_half.flush().await.map_err(|e| e.to_string())?;
                }
                continue;
            }
            _ = async {
                match next_outbound_at {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                next_outbound_at = None;
                continue;
            }
            _ = async {
                if assembler.has_pending() {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                if let Some(ann) = assembler.flush_stale(Duration::from_secs(5)) {
                    let _ = engine.process_announce(ann);
                }
                continue;
            }
            _ = tokio::time::sleep_until(keepalive_deadline) => {
                if ping_sent_at.is_none() {
                    write_irc_line(&mut write_half, "PING :monarr-keepalive").await?;
                    write_half.flush().await.map_err(|e| e.to_string())?;
                    ping_sent_at = Some(tokio::time::Instant::now());
                    continue;
                } else {
                    return Err(format!(
                        "IRC read idle / PING keepalive timed out after {}s",
                        IRC_READ_IDLE_TIMEOUT.as_secs()
                    ));
                }
            }
            maybe_out = rx_out.recv(), if next_outbound_at.is_none() => {
                if let Some(out) = maybe_out {
                    if engine.is_kill_switched()
                        || engine.is_network_kill_switched(&net.name)
                        || out.proof.email_uid == 0
                        || out.proof.thread_id.trim().is_empty()
                        || out.proof.sender_email.trim().is_empty()
                        || has_irc_control_chars(&out.target)
                        || out.target.trim().is_empty()
                        || is_blocked_btn_reply_target(&out.target)
                    {
                        let reason = format!(
                            "blocked unverified outbound IRC PRIVMSG to '{}' (email_uid={})",
                            sanitize_irc_field(&out.target),
                            out.proof.email_uid
                        );
                        engine.trigger_network_disconnect(&net.name, reason.clone());
                        let _ = write_half
                            .write_all(b"QUIT\r\n")
                            .await;
                        let _ = write_half.flush().await;
                        return Err(reason);
                    }
                    let safe_target = sanitize_irc_field(out.target.trim());
                    let safe_line = sanitize_irc_field(&out.line);
                    if safe_line.trim().is_empty() {
                        continue;
                    }
                    engine.record_authorized_send(&net.name, &out);
                    write_irc_line(
                        &mut write_half,
                        &format!("PRIVMSG {safe_target} :{safe_line}"),
                    )
                    .await?;
                    write_half.flush().await.map_err(|e| e.to_string())?;
                    let hist_key = safe_target.to_ascii_lowercase();
                    let entry = format!("[{}] <{}> {}", Utc::now().format("%H:%MZ"), safe_nick, safe_line);
                    channel_history.push(hist_key, entry);
                    if out.target.starts_with('#') {
                        engine.record_channel_line(
                            &net.name,
                            &out.target,
                            ChannelTranscriptLine {
                                at: Utc::now(),
                                kind: "privmsg".to_string(),
                                sender: net.nick.clone(),
                                text: out.line.clone(),
                                is_self: true,
                                authorized_email_uid: Some(out.proof.email_uid),
                            },
                        );
                    }
                    info!(
                        network = %net.name,
                        target = %out.target,
                        email_uid = out.proof.email_uid,
                        thread_id = %out.proof.thread_id,
                        "sent email-authorized IRC bridge reply"
                    );
                    next_outbound_at =
                        Some(tokio::time::Instant::now() + Duration::from_millis(600));
                }
                continue;
            }
            res = lines.next_line() => res.map_err(|e| e.to_string())?,
        };
        let Some(line) = line_opt else {
            return Ok(());
        };
        last_rx = tokio::time::Instant::now();
        ping_sent_at = None;

        if let Some(ping_rest) = line.strip_prefix("PING ") {
            let safe_ping = sanitize_irc_field(ping_rest);
            write_irc_line(&mut write_half, &format!("PONG {safe_ping}")).await?;
            write_half.flush().await.map_err(|e| e.to_string())?;
            continue;
        }

        if sasl_state == SaslState::AwaitingPlus && line.starts_with("AUTHENTICATE +") {
            if let (Some(user), Some(pass)) = (&net.sasl_username, &net.sasl_password) {
                let pass_str = pass.expose_secret();
                if has_irc_control_chars(user) || has_irc_control_chars(pass_str) {
                    let _ = write_half.write_all(b"QUIT\r\n").await;
                    let _ = write_half.flush().await;
                    return Err("SASL credentials contain invalid control characters".to_string());
                }
                let raw = format!("\0{user}\0{pass_str}");
                let b64 = base64::engine::general_purpose::STANDARD.encode(raw.as_bytes());
                let cmd = format!("AUTHENTICATE {b64}\r\n");
                write_half
                    .write_all(cmd.as_bytes())
                    .await
                    .map_err(|e| e.to_string())?;
                write_half.flush().await.map_err(|e| e.to_string())?;
                sasl_state = SaslState::AwaitingOutcome;
            }
            continue;
        }

        let tokens: Vec<&str> = line.split_whitespace().collect();
        let cmd_tok = tokens.get(1).copied();

        if sasl_state == SaslState::Requested {
            if let Some((subcmd, caps)) = parse_cap_subcommand(&tokens) {
                if subcmd.eq_ignore_ascii_case("ACK")
                    && caps.iter().any(|c| c.eq_ignore_ascii_case("sasl"))
                {
                    write_half
                        .write_all(b"AUTHENTICATE PLAIN\r\n")
                        .await
                        .map_err(|e| e.to_string())?;
                    write_half.flush().await.map_err(|e| e.to_string())?;
                    sasl_state = SaslState::AwaitingPlus;
                    continue;
                }
                if subcmd.eq_ignore_ascii_case("NAK") {
                    warn!(network = %net.name, "IRC server returned CAP NAK for sasl; ending capability negotiation");
                    write_half
                        .write_all(b"CAP END\r\n")
                        .await
                        .map_err(|e| e.to_string())?;
                    write_half.flush().await.map_err(|e| e.to_string())?;
                    sasl_state = SaslState::Completed;
                    continue;
                }
            }
        }

        if matches!(cmd_tok, Some("903" | "904" | "905" | "906")) {
            match cmd_tok {
                Some("903") => {
                    info!(network = %net.name, "SASL authentication succeeded (903); sending CAP END");
                    write_half
                        .write_all(b"CAP END\r\n")
                        .await
                        .map_err(|e| e.to_string())?;
                    write_half.flush().await.map_err(|e| e.to_string())?;
                    sasl_state = SaslState::Completed;
                    if welcomed && !net.join_on_invite_only && join_sent.is_empty() {
                        pending_join_at = Some(tokio::time::Instant::now());
                    }
                }
                Some(fail_code) => {
                    warn!(network = %net.name, code = %fail_code, "SASL authentication failed; disconnecting for backoff");
                    let _ = write_half.write_all(b"QUIT\r\n").await;
                    let _ = write_half.flush().await;
                    return Err(format!("SASL authentication failed ({fail_code}); backing off"));
                }
                None => {}
            }
            continue;
        }

        if cmd_tok == Some("PONG") || tokens.first().copied() == Some("PONG") {
            continue;
        }

        if !welcomed && matches!(cmd_tok, Some("001" | "376" | "422")) {
            welcomed = true;
            {
                let mut tel = engine.telemetry.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(t) = tel.get_mut(&net.name) {
                    t.connected = true;
                    t.last_connected_at = Some(Utc::now());
                    t.last_error = None;
                }
            }
            let mut has_pending_auth = false;
            if let Some(ref pw) = net.nickserv_password {
                let pw_str = sanitize_irc_field(pw.expose_secret().trim());
                if !pw_str.is_empty() {
                    write_irc_line(&mut write_half, &format!("PRIVMSG NickServ :IDENTIFY {pw_str}"))
                        .await?;
                    has_pending_auth = true;
                    info!(network = %net.name, "sent NickServ IDENTIFY");
                }
            }
            if let (Some(bot), Some(cmd)) = (&net.invite_bot, &net.invite_command) {
                let bot_raw = bot.trim();
                let cmd_raw = cmd.expose_secret().trim();
                let safe_bot = sanitize_irc_field(bot_raw);
                let safe_cmd = sanitize_irc_field(cmd_raw);
                if is_forbidden_irc_invite(&safe_bot, &safe_cmd) {
                    error!(
                        network = %net.name,
                        invite_bot = %safe_bot,
                        "blocked forbidden IRC invite to CableGuy or containing IRCKey"
                    );
                } else if has_irc_control_chars(bot_raw) {
                    warn!(network = %net.name, "blocked IRC invite_bot containing control characters");
                } else if !safe_bot.is_empty() && !safe_cmd.is_empty() {
                    has_pending_auth = true;
                    if engine.allow_invite(&net.name, net.max_invites_per_hour) {
                        write_irc_line(
                            &mut write_half,
                            &format!("PRIVMSG {safe_bot} :{safe_cmd}"),
                        )
                        .await?;
                        info!(network = %net.name, invite_bot = %safe_bot, "sent single rate-capped IRC invite request");
                    } else {
                        warn!(network = %net.name, max_invites = net.max_invites_per_hour, "IRC invite rate limit reached; suppressing invite command");
                    }
                }
            }
            if !net.join_on_invite_only {
                if !matches!(sasl_state, SaslState::NotUsed | SaslState::Completed) {
                    // Defer channel JOIN until SASL 903 + CAP END completes.
                } else if has_pending_auth {
                    pending_join_at = Some(tokio::time::Instant::now() + Duration::from_secs(4));
                } else {
                    for chan in &net.channels {
                        if has_irc_control_chars(chan) || chan.trim().is_empty() {
                            warn!(network = %net.name, "refusing to JOIN invalid IRC channel containing control chars");
                            continue;
                        }
                        if is_blocked_btn_autojoin_channel(chan) {
                            warn!(network = %net.name, channel = %chan, "refusing to auto-join #BTN-Support (BTN policy forbids idle/bot presence)");
                            continue;
                        }
                        let safe_chan = sanitize_irc_field(chan.trim());
                        let key = safe_chan.to_ascii_lowercase();
                        if join_sent.insert(key) {
                            write_irc_line(&mut write_half, &format!("JOIN {safe_chan}")).await?;
                        }
                    }
                }
            }
            write_half.flush().await.map_err(|e| e.to_string())?;
            continue;
        }

        if cmd_tok == Some("396") {
            let clean_line = redact_irc_line(&strip_irc_formatting(&line), net);
            info!(network = %net.name, line = %clean_line, "IRC vHost/cloak applied");
            if let Some(existing) = pending_join_at {
                pending_join_at =
                    Some(existing.min(tokio::time::Instant::now() + Duration::from_secs(1)));
            }
            continue;
        }

        if cmd_tok == Some("332") {
            // Format: :<server> 332 <nick> <#chan> :<topic>
            if let Some(chan_raw) = tokens.get(3) {
                let chan = chan_raw.trim_start_matches(':');
                if chan.starts_with('#') {
                    if let Some((_, topic_raw)) = line
                        .strip_prefix(':')
                        .and_then(|rest| rest.split_once(" :"))
                    {
                        let clean_topic = redact_irc_line(&strip_irc_formatting(topic_raw), net)
                            .trim()
                            .to_string();
                        if !clean_topic.is_empty() {
                            engine.record_channel_line(
                                &net.name,
                                chan,
                                ChannelTranscriptLine {
                                    at: Utc::now(),
                                    kind: "topic".to_string(),
                                    sender: "TOPIC".to_string(),
                                    text: clean_topic,
                                    is_self: false,
                                    authorized_email_uid: None,
                                },
                            );
                        }
                    }
                }
            }
            continue;
        }

        if cmd_tok == Some("433") {
            let clean_line = redact_irc_line(&strip_irc_formatting(&line), net);
            warn!(network = %net.name, line = %clean_line, "IRC 433 nickname in use; closing cleanly for exponential backoff");
            let _ = write_half.write_all(b"QUIT\r\n").await;
            let _ = write_half.flush().await;
            return Err("IRC 433 nickname already in use; backing off".to_string());
        }

        if let Some(code) = cmd_tok.filter(|c| matches!(*c, "471" | "473" | "474" | "475" | "477"))
        {
            let clean_line = redact_irc_line(&strip_irc_formatting(&line), net);
            warn!(network = %net.name, code = %code, line = %clean_line, "IRC server notice/error");
            continue;
        }

        if let Some((sender, target, notice_body)) = parse_irc_notice(&line) {
            if sender.eq_ignore_ascii_case(&net.nick) {
                let clean_body = strip_irc_formatting(&notice_body).trim().to_string();
                if !engine.was_recently_authorized(&net.name, &target, &clean_body) {
                    let preview: String = clean_body.chars().take(120).collect();
                    let reason = format!(
                        "unauthorized self-speech NOTICE observed from '{sender}' to '{target}': {preview}"
                    );
                    engine.trigger_emergency_disconnect(&net.name, reason.clone());
                    let _ = write_half.write_all(b"QUIT\r\n").await;
                    let _ = write_half.flush().await;
                    return Err(reason);
                }
            }
            if sender.eq_ignore_ascii_case("NickServ") || sender.eq_ignore_ascii_case("CableGuy") {
                let clean_notice = redact_irc_line(&strip_irc_formatting(&notice_body), net);
                info!(network = %net.name, sender = %sender, notice = %clean_notice, "IRC service notice");
                let low = clean_notice.to_ascii_lowercase();
                if sender.eq_ignore_ascii_case("NickServ")
                    && (low.contains("identified")
                        || low.contains("password accepted")
                        || low.contains("logged in")
                        || low.contains("now recognized"))
                {
                    if let Some(existing) = pending_join_at {
                        pending_join_at = Some(
                            existing.min(tokio::time::Instant::now() + Duration::from_secs(1)),
                        );
                    }
                }
            }
            continue;
        }

        if let Some((sender, invited_chan)) = parse_irc_invite(&line) {
            if has_irc_control_chars(&invited_chan)
                || invited_chan.trim().is_empty()
                || is_blocked_btn_autojoin_channel(&invited_chan)
                || is_forbidden_irc_invite(&sender, &invited_chan)
            {
                warn!(
                    network = %net.name,
                    sender = %sender,
                    channel = %sanitize_irc_field(&invited_chan),
                    "blocked forbidden or invalid IRC INVITE"
                );
                continue;
            }
            let safe_chan = sanitize_irc_field(invited_chan.trim());
            if net.channels.is_empty()
                || net
                    .channels
                    .iter()
                    .any(|c| c.eq_ignore_ascii_case(&safe_chan))
            {
                let key = safe_chan.to_ascii_lowercase();
                let already_joined = {
                    let tel = engine.telemetry.lock().unwrap_or_else(|e| e.into_inner());
                    tel.get(&net.name).is_some_and(|t| {
                        t.joined_channels
                            .iter()
                            .any(|c| c.eq_ignore_ascii_case(&safe_chan))
                    })
                };
                if !already_joined && join_sent.insert(key) {
                    write_irc_line(&mut write_half, &format!("JOIN {safe_chan}")).await?;
                    write_half.flush().await.map_err(|e| e.to_string())?;
                    info!(network = %net.name, channel = %safe_chan, "joined invited IRC channel");
                }
            }
            continue;
        }

        if cmd_tok == Some("JOIN") {
            let is_self = parse_irc_prefix_nick(&line)
                .map(|n| n.eq_ignore_ascii_case(&net.nick))
                .unwrap_or(false);
            if is_self {
                if let Some(chan_raw) = tokens.get(2) {
                    let chan = chan_raw.trim_start_matches(':').to_string();
                    if !chan.is_empty() {
                        let mut tel = engine.telemetry.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(t) = tel.get_mut(&net.name) {
                            t.joined_channels.insert(chan.clone());
                        }
                        drop(tel);
                        engine.record_channel_line(
                            &net.name,
                            &chan,
                            ChannelTranscriptLine {
                                at: Utc::now(),
                                kind: "join".to_string(),
                                sender: net.nick.clone(),
                                text: String::new(),
                                is_self: true,
                                authorized_email_uid: None,
                            },
                        );
                        info!(network = %net.name, channel = %chan, "joined IRC channel");
                    }
                }
            }
            continue;
        }

        if cmd_tok == Some("PART") {
            let is_self = parse_irc_prefix_nick(&line)
                .map(|n| n.eq_ignore_ascii_case(&net.nick))
                .unwrap_or(false);
            if is_self {
                if let Some(chan_raw) = tokens.get(2) {
                    let chan = chan_raw.trim_start_matches(':');
                    join_sent.remove(&chan.to_ascii_lowercase());
                    let mut tel = engine.telemetry.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(t) = tel.get_mut(&net.name) {
                        t.joined_channels.retain(|c| !c.eq_ignore_ascii_case(chan));
                    }
                }
            }
            continue;
        }

        if cmd_tok == Some("KICK") {
            if let (Some(chan_raw), Some(target)) = (tokens.get(2), tokens.get(3)) {
                if target.eq_ignore_ascii_case(&net.nick) {
                    let chan = chan_raw.trim_start_matches(':');
                    join_sent.remove(&chan.to_ascii_lowercase());
                    let mut tel = engine.telemetry.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(t) = tel.get_mut(&net.name) {
                        t.joined_channels.retain(|c| !c.eq_ignore_ascii_case(chan));
                    }
                    warn!(network = %net.name, channel = %chan, "kicked from IRC channel");
                }
            }
            continue;
        }

        if let Some((nick, chan, msg)) = parse_irc_privmsg(&line) {
            let unwrapped = if let Some(rest) = msg.strip_prefix("\x01ACTION ") {
                rest.trim_end_matches('\x01')
            } else if msg.starts_with('\x01') {
                continue;
            } else {
                msg.as_str()
            };
            let clean_unredacted = strip_irc_formatting(unwrapped).trim().to_string();
            let clean = redact_irc_line(&strip_irc_formatting(unwrapped), net)
                .trim()
                .to_string();

            // Self-speech / echo watchdog: any outbound PRIVMSG or server echo from our own nick
            // that does NOT match an email-authorized send within 60s trips the emergency kill-switch.
            if nick.eq_ignore_ascii_case(&net.nick)
                && !engine.was_recently_authorized(&net.name, &chan, &clean_unredacted)
            {
                let preview: String = clean.chars().take(120).collect();
                let reason = format!(
                    "unauthorized self-speech PRIVMSG observed from '{nick}' in '{chan}': {preview}"
                );
                engine.trigger_emergency_disconnect(&net.name, reason.clone());
                let _ = write_half.write_all(b"QUIT\r\n").await;
                let _ = write_half.flush().await;
                return Err(reason);
            }

            if chan.starts_with('#') && !clean.is_empty() {
                engine.record_channel_line(
                    &net.name,
                    &chan,
                    ChannelTranscriptLine {
                        at: Utc::now(),
                        kind: "privmsg".to_string(),
                        sender: nick.clone(),
                        text: clean.clone(),
                        is_self: nick.eq_ignore_ascii_case(&net.nick),
                        authorized_email_uid: None,
                    },
                );
            }

            let bot_ok = is_announce_sender_allowed(net, &nick);
            let chan_ok = chan.starts_with('#')
                && (net.channels.is_empty()
                    || net.channels.iter().any(|c| c.eq_ignore_ascii_case(&chan)));
            if bot_ok && chan_ok {
                for ann in assembler.feed(net, &msg) {
                    let _ = engine.process_announce(ann);
                }
            }

            if !is_ignored_mention_sender(&nick, net) && !clean.is_empty() {
                let is_dm = chan.eq_ignore_ascii_case(&net.nick);
                let is_mention = chan.starts_with('#') && message_mentions_nick(&clean, &net.nick);
                let hist_key = if is_dm {
                    nick.to_ascii_lowercase()
                } else {
                    chan.to_ascii_lowercase()
                };

                if is_dm || is_mention {
                    let ctx_snapshot = channel_history.snapshot(&hist_key);
                    engine.publish_irc_mention(
                        &net.name,
                        if is_dm { "DM" } else { &chan },
                        &nick,
                        is_dm,
                        clean.clone(),
                        ctx_snapshot,
                    );
                }

                let hist_entry = format!("[{}] <{}> {}", Utc::now().format("%H:%MZ"), nick, clean);
                channel_history.push(hist_key, hist_entry);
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
        "IRC & RSS Racer (Listen-Only / Metrics)"
    }

    fn description(&self) -> &'static str {
        "Listen-only real-time IRC announce observer for BTN/PTP release-timing metrics"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        debug!(
            listen_only = self.cfg.listen_only,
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
        loop {
            if self.is_kill_switched() {
                break;
            }
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = self.disconnect_notify.notified() => {
                    if self.is_kill_switched() {
                        break;
                    }
                }
            }
        }
        for h in handles {
            let _ = h.await;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::SecretString;

    #[test]
    fn strips_mirc_colors_and_parses_btn_and_ptp_announces() {
        let btn_raw = "\x0307Abbott Elementary\x0f | \x0303S06E07\x0f | \x02One Hundred\x02 | 720p / WEB-DL / MKV / H.264 | \x0311Abbott.Elementary.S06E07.One.Hundred.720p.AMZN.WEB-DL.DDP5.1.H.264-NTb\x0f | 1.12 GiB | https://broadcasthe.net/torrents.php?id=991&torrentid=445566";
        let btn_net = IrcNetworkConfig {
            name: "btn".into(),
            tracker_preset: Some("btn".into()),
            ..Default::default()
        };
        let ann = parse_announce_for_network(&btn_net, btn_raw).unwrap();
        assert_eq!(ann.tracker, "btn");
        assert_eq!(
            ann.title,
            "Abbott.Elementary.S06E07.One.Hundred.720p.AMZN.WEB-DL.DDP5.1.H.264-NTb"
        );
        assert_eq!(ann.download_url, "irc://btn/torrent/445566");
        assert!(ann.size_bytes > 1_000_000_000);
        assert!(ann.is_freeleech);

        let ptp_raw = "\x0304Sinners [2025]\x0f - H.264 / MKV / WEB / 1080p - Freeleech - https://passthepopcorn.me/torrents.php?id=1122&torrentid=778899 - 8.40 GiB";
        let ptp_net = IrcNetworkConfig {
            name: "ptp".into(),
            tracker_preset: Some("ptp".into()),
            ..Default::default()
        };
        let ptp = parse_announce_for_network(&ptp_net, ptp_raw).unwrap();
        assert_eq!(ptp.tracker, "ptp");
        assert!(ptp.title.contains("Sinners [2025]"));
        assert_eq!(ptp.download_url, "irc://ptp/torrent/778899");
        assert!(ptp.is_freeleech);
    }

    #[test]
    fn rate_limiter_enforces_max_grabs_per_hour_when_active() {
        let events = EventBus::default();
        let cfg = RacerConfig {
            listen_only: false,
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
                except_uploaders: Vec::new(),
                exclude_foreign: false,
                require_dual_audio: false,
                fasttorrent_only: false,
                categories: Vec::new(),
            }],
            ..Default::default()
        };
        let engine = RacerEngine::new(cfg, events);
        let ann = IrcAnnounce {
            tracker: "ptp".into(),
            title: "Movie.2024.2160p.REMUX".into(),
            download_url: "https://tracker.test/dl/1.torrent".into(),
            size_bytes: 1024 * 1024 * 1024,
            is_freeleech: true,
            metadata: None,
        };
        assert!(engine.process_announce(ann.clone()).is_some());
        assert!(engine.process_announce(ann.clone()).is_some());
        assert!(engine.process_announce(ann).is_none());
    }

    #[test]
    fn catalog_mode_publishes_racer_catalog_when_listen_only_false_and_no_filters() {
        let events = EventBus::default();
        let mut rx = events.subscribe();
        let cfg = RacerConfig {
            listen_only: false,
            irc_networks: vec![],
            filters: vec![],
            ..Default::default()
        };
        let engine = RacerEngine::new(cfg, events);
        let ann = IrcAnnounce {
            tracker: "btn".into(),
            title: "Show.S01E01.720p.WEB-DL-NTb".into(),
            download_url: "irc://btn/torrent/123456".into(),
            size_bytes: 512 * 1024 * 1024,
            is_freeleech: true,
            metadata: None,
        };
        let matched = engine.process_announce(ann).expect("catalog match expected");
        assert_eq!(matched.filter_name, "catalog");
        assert_eq!(matched.delay_secs, 0);
        let ev = rx.try_recv().expect("ReleaseAnnounced event expected");
        match ev {
            MonarrEvent::ReleaseAnnounced {
                source,
                tracker,
                download_url,
                ..
            } => {
                assert_eq!(source, "racer:catalog");
                assert_eq!(tracker, "btn");
                assert_eq!(download_url, "irc://btn/torrent/123456");
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn live_irc_listen_only_invite_flow_sends_zero_channel_spam() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_client_lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_clone = Arc::clone(&seen_client_lines);

        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(socket);
            let mut lines = BufReader::new(r).lines();

            w.write_all(b"PING :nonce123\r\n").await.unwrap();
            w.flush().await.unwrap();

            while let Ok(Some(line)) = lines.next_line().await {
                seen_clone
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(line.clone());
                if line.starts_with("PONG :nonce123") {
                    w.write_all(b":irc.test 001 monarrbot :Welcome\r\n")
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                } else if line.starts_with("PRIVMSG BroBot :ENTER #BTN-Announce") {
                    w.write_all(b":BroBot!bot@irc.test INVITE monarrbot :#BTN-Announce\r\n")
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                } else if line.starts_with("JOIN #BTN-Announce") {
                    w.write_all(b":monarrbot!u@host JOIN :#BTN-Announce\r\n")
                        .await
                        .unwrap();
                    w.write_all(
                        b":BroBot!bot@irc.test PRIVMSG #BTN-Announce :Abbott Elementary | \x0303S06E07\x0f | Abbott.Elementary.S06E07.720p.WEB-DL-NTb | 1.1 GiB | https://broadcasthe.net/torrents.php?id=10&torrentid=55555\r\n",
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
            listen_only: true,
            irc_networks: vec![IrcNetworkConfig {
                name: "btn".into(),
                tracker_preset: Some("btn".into()),
                server: "127.0.0.1".into(),
                port: addr.port(),
                use_tls: false,
                nick: "monarrbot".into(),
                invite_bot: Some("BroBot".into()),
                invite_command: Some(SecretString::new("ENTER #BTN-Announce monarrbot secretkey")),
                join_on_invite_only: true,
                channels: vec!["#BTN-Announce".into()],
                announce_bot: Some("BroBot".into()),
                reconnect_delay_secs: 1,
                max_reconnect_delay_secs: 4,
                max_invites_per_hour: 2,
                ..Default::default()
            }],
            filters: vec![],
            ..Default::default()
        };

        let engine = RacerEngine::new(cfg, events);
        let engine_status = engine.clone();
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
                source,
                tracker,
                title,
                download_url,
                is_freeleech,
                ..
            } => {
                assert_eq!(source, "racer:listen_only");
                assert_eq!(tracker, "btn");
                assert_eq!(title, "Abbott.Elementary.S06E07.720p.WEB-DL-NTb");
                assert_eq!(download_url, "irc://btn/torrent/55555");
                assert!(is_freeleech);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let snap = engine_status.status_snapshot();
        assert_eq!(snap["listen_only"], true);
        assert_eq!(snap["networks"][0]["announces_seen"], 1);

        cancel.cancel();
        let _ = task.await;

        let sent = seen_client_lines.lock().unwrap().clone();
        assert!(sent.iter().any(|l| l.starts_with("PRIVMSG BroBot :ENTER")));
        assert!(!sent.iter().any(|l| l.starts_with("PRIVMSG #BTN-Announce")));
        assert!(!sent
            .iter()
            .any(|l| l.starts_with("WHO") || l.starts_with("LIST") || l.starts_with("NAMES")));
    }

    #[test]
    fn btn_multiline_assembler_parses_barney_four_line_format_and_ignores_chatter() {
        let net = IrcNetworkConfig {
            name: "btn".into(),
            tracker_preset: Some("btn".into()),
            ..Default::default()
        };
        let mut asm = BtnMultiLineAssembler::new();

        assert!(asm.feed(&net, "Random chatter in #BTN").is_empty());
        assert!(asm
            .feed(&net, "\x02NOW BROADCASTING!\x02 [ \x0311The Show S06E07 720p WEB-DL DD 5.1 H.264 - LP\x0f ]")
            .is_empty());
        assert!(asm
            .feed(&net, "[ Title: S06E07 ] [ Series: The Show ]")
            .is_empty());
        assert!(asm
            .feed(&net, "[ 2010 ] [ Episode ] [ MKV | x264 | WEB | P2P | TVDB: 42932 | 2.45 GB ] [ Uploader: Uploader1 ]")
            .is_empty());
        let out = asm.feed(
            &net,
            "[ https://broadcasthe.net/torrents.php?id=7338 / https://broadcasthe.net/torrents.php?action=download&id=9116 ]",
        );
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].title,
            "The Show S06E07 720p WEB-DL DD 5.1 H.264 - LP"
        );
        assert_eq!(out[0].download_url, "irc://btn/torrent/9116");
        assert_eq!(out[0].size_bytes, 2_450_000_000);
        assert!(out[0].is_freeleech);

        // No TVDB and no size variant
        assert!(asm
            .feed(&net, "NOW BROADCASTING! [ Other Show S01E02 1080p WEB-DL ]")
            .is_empty());
        assert!(asm
            .feed(&net, "[ Title: S01E02 ] [ Series: Other Show ]")
            .is_empty());
        assert!(asm
            .feed(
                &net,
                "[ 2026 ] [ Episode ] [ MKV | x265 | WEB | P2P ] [ Uploader: Anon ]"
            )
            .is_empty());
        let out2 = asm.feed(
            &net,
            "[ https://broadcasthe.net/torrents.php?id=100 / https://broadcasthe.net/torrents.php?action=download&id=202 ]",
        );
        assert_eq!(out2.len(), 1);
        assert_eq!(out2[0].download_url, "irc://btn/torrent/202");
        assert_eq!(out2[0].size_bytes, 0);
    }

    #[test]
    fn nick_mention_uses_word_boundaries() {
        assert!(message_mentions_nick("testusr: welcome!", "testusr"));
        assert!(message_mentions_nick(
            "hey @TESTUSR check this out",
            "testusr"
        ));
        assert!(message_mentions_nick("thanks testusr", "testusr"));
        assert!(!message_mentions_nick("nottestusrfoo is online", "testusr"));
        assert!(!message_mentions_nick(
            "testusr_alt is someone else",
            "testusr"
        ));
    }

    #[tokio::test]
    async fn btn_nickserv_autojoin_mention_buffer_and_user_reply_work_cleanly() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_client_lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_clone = Arc::clone(&seen_client_lines);

        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(socket);
            let mut lines = BufReader::new(r).lines();
            let mut script_started = false;

            while let Ok(Some(line)) = lines.next_line().await {
                seen_clone
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(line.clone());
                if line.starts_with("USER ") {
                    w.write_all(b":irc.test 001 testusr :Welcome\r\n")
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                } else if line.starts_with("PRIVMSG NickServ :IDENTIFY ns_secret") {
                    w.write_all(
                        b":NickServ!services@irc.test NOTICE testusr :Password accepted - you are now recognized.\r\n",
                    )
                    .await
                    .unwrap();
                    w.write_all(b":testusr!u@host JOIN :#BTN\r\n")
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                } else if line.starts_with("JOIN #BTN-Announce") && !script_started {
                    script_started = true;
                    w.write_all(b":testusr!u@host JOIN :#BTN-Announce\r\n")
                        .await
                        .unwrap();
                    w.write_all(
                        b":Barney!bot@irc.test PRIVMSG #BTN-Announce :NOW BROADCASTING! [ Abbott Elementary S06E07 1080p WEB-DL ]\r\n",
                    )
                    .await
                    .unwrap();
                    w.write_all(
                        b":Barney!bot@irc.test PRIVMSG #BTN-Announce :[ Title: S06E07 ] [ Series: Abbott Elementary ]\r\n",
                    )
                    .await
                    .unwrap();
                    w.write_all(
                        b":Barney!bot@irc.test PRIVMSG #BTN-Announce :[ 2026 ] [ Episode ] [ MKV | H.264 | WEB | TVDB: 402332 | 1.50 GB ] [ Uploader: Up1 ]\r\n",
                    )
                    .await
                    .unwrap();
                    w.write_all(
                        b":Barney!bot@irc.test PRIVMSG #BTN-Announce :[ https://broadcasthe.net/torrents.php?id=500 / https://broadcasthe.net/torrents.php?action=download&id=99001 ]\r\n",
                    )
                    .await
                    .unwrap();
                    w.write_all(b":alice!u@host PRIVMSG #BTN :anyone watching tonight?\r\n")
                        .await
                        .unwrap();
                    w.write_all(b":alice!u@host PRIVMSG #BTN :hey testusr check this\r\n")
                        .await
                        .unwrap();
                    w.write_all(b":bob!u@host PRIVMSG testusr :hi there\r\n")
                        .await
                        .unwrap();
                    w.write_all(
                        b":NickServ!s@irc.test PRIVMSG testusr :testusr ignored service msg\r\n",
                    )
                    .await
                    .unwrap();
                    w.flush().await.unwrap();
                } else if line == "QUIT" {
                    break;
                }
            }
        });

        let events = EventBus::default();
        let mut rx = events.subscribe();
        let cfg = RacerConfig {
            listen_only: true,
            irc_networks: vec![IrcNetworkConfig {
                name: "btn".into(),
                tracker_preset: Some("btn".into()),
                server: "127.0.0.1".into(),
                port: addr.port(),
                use_tls: false,
                nick: "testusr".into(),
                nickserv_password: Some(SecretString::new("ns_secret")),
                join_on_invite_only: false,
                channels: vec!["#BTN-Announce".into(), "#BTN".into()],
                announce_bot: Some("Barney".into()),
                reconnect_delay_secs: 1,
                max_reconnect_delay_secs: 4,
                ..Default::default()
            }],
            ..Default::default()
        };

        let engine = RacerEngine::new(cfg, events);
        let engine_ref = engine.clone();
        let cancel = CancellationToken::new();
        let cancel_run = cancel.clone();
        let task = tokio::spawn(async move {
            let _ = engine.run(cancel_run).await;
        });

        let mut saw_release = false;
        let mut saw_chan_mention = false;
        let mut saw_dm = false;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !(saw_release && saw_chan_mention && saw_dm) {
            let ev = tokio::time::timeout_at(deadline, rx.recv())
                .await
                .unwrap()
                .unwrap();
            match ev {
                MonarrEvent::ReleaseAnnounced {
                    download_url,
                    title,
                    ..
                } => {
                    assert_eq!(title, "Abbott Elementary S06E07 1080p WEB-DL");
                    assert_eq!(download_url, "irc://btn/torrent/99001");
                    saw_release = true;
                }
                MonarrEvent::IrcMentioned {
                    is_direct_message: false,
                    channel,
                    sender,
                    message,
                    context_lines,
                    ..
                } => {
                    assert_eq!(channel, "#BTN");
                    assert_eq!(sender, "alice");
                    assert_eq!(message, "hey testusr check this");
                    assert!(context_lines
                        .iter()
                        .any(|l| l.contains("anyone watching tonight?")));
                    saw_chan_mention = true;
                }
                MonarrEvent::IrcMentioned {
                    is_direct_message: true,
                    sender,
                    message,
                    ..
                } => {
                    assert_eq!(sender, "bob");
                    assert_eq!(message, "hi there");
                    saw_dm = true;
                }
                _ => {}
            }
        }

        let valid_proof = EmailBridgeReplyProof {
            email_uid: 42,
            thread_id: "tid-abc123".into(),
            sender_email: "owner@example.com".into(),
        };

        // Send user-approved reply back to #BTN, verify #BTN-Announce is blocked.
        let blocked = engine_ref.send_irc_reply(
            "btn",
            "#BTN-Announce",
            vec!["nope".into()],
            &["#BTN-Announce".into()],
            valid_proof.clone(),
        );
        assert!(blocked.is_err());
        assert!(!engine_ref.is_kill_switched());
        let sent_cnt = engine_ref
            .send_irc_reply(
                "btn",
                "#BTN",
                vec!["on it!".into()],
                &["#BTN-Announce".into()],
                valid_proof,
            )
            .unwrap();
        assert_eq!(sent_cnt, 1);

        tokio::time::sleep(Duration::from_millis(200)).await;
        let snap = engine_ref.status_snapshot();
        let joined: Vec<String> =
            serde_json::from_value(snap["networks"][0]["joined_channels"].clone()).unwrap();
        assert!(joined.contains(&"#BTN".to_string()));
        assert!(joined.contains(&"#BTN-Announce".to_string()));
        assert_eq!(snap["outbound_messages_sent"], 1);
        assert_eq!(snap["kill_switched"], false);

        cancel.cancel();
        let _ = task.await;

        let sent = seen_client_lines.lock().unwrap().clone();
        assert!(!sent.iter().any(|l| l.eq_ignore_ascii_case("JOIN #BTN")));
        assert_eq!(
            sent.iter()
                .filter(|l| l.starts_with("JOIN #BTN-Announce"))
                .count(),
            1
        );
        assert!(sent.iter().any(|l| l == "PRIVMSG #BTN :on it!"));
        assert!(!sent.iter().any(|l| l.starts_with("PRIVMSG #BTN-Announce")));
        assert!(!sent
            .iter()
            .any(|l| l.starts_with("WHO") || l.starts_with("LIST") || l.starts_with("NAMES")));
    }

    #[tokio::test]
    async fn unauthorized_self_speech_triggers_immediate_kill_switch_and_quit() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen_client_lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_clone = Arc::clone(&seen_client_lines);

        let srv = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(socket);
            let mut lines = BufReader::new(r).lines();

            while let Ok(Some(line)) = lines.next_line().await {
                seen_clone
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(line.clone());
                if line.starts_with("USER ") {
                    w.write_all(b":irc.test 001 testusr :Welcome\r\n")
                        .await
                        .unwrap();
                    w.write_all(b":testusr!u@host JOIN :#BTN\r\n")
                        .await
                        .unwrap();
                    // Unsolicited self-speech / rogue echo that did not come through email bridge:
                    w.write_all(b":testusr!u@host PRIVMSG #BTN :rogue message\r\n")
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                } else if line == "QUIT" {
                    break;
                }
            }
        });

        let events = EventBus::default();
        let cfg = RacerConfig {
            listen_only: true,
            irc_networks: vec![IrcNetworkConfig {
                name: "btn".into(),
                tracker_preset: Some("btn".into()),
                server: "127.0.0.1".into(),
                port: addr.port(),
                use_tls: false,
                nick: "testusr".into(),
                join_on_invite_only: false,
                channels: vec!["#BTN".into()],
                reconnect_delay_secs: 1,
                max_reconnect_delay_secs: 2,
                ..Default::default()
            }],
            ..Default::default()
        };

        let engine = RacerEngine::new(cfg, events);
        let engine_ref = engine.clone();
        let cancel = CancellationToken::new();
        let cancel_run = cancel.clone();
        let task = tokio::spawn(async move { engine.run(cancel_run).await });

        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("kill-switched network task must exit without reconnecting")
            .unwrap()
            .unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(2), srv).await;

        assert!(engine_ref.is_kill_switched());
        let snap = engine_ref.status_snapshot();
        assert_eq!(snap["kill_switched"], true);
        assert!(snap["kill_switch_reason"]
            .as_str()
            .unwrap()
            .contains("rogue message"));

        // Subsequent send_irc_reply calls are refused immediately.
        let refused = engine_ref.send_irc_reply(
            "btn",
            "#BTN",
            vec!["hi".into()],
            &[],
            EmailBridgeReplyProof {
                email_uid: 1,
                thread_id: "tid-1".into(),
                sender_email: "owner@example.com".into(),
            },
        );
        assert!(refused.is_err());

        let sent = seen_client_lines.lock().unwrap().clone();
        assert!(sent.iter().any(|l| l == "QUIT"));
    }

    #[tokio::test]
    async fn invalid_email_proof_rejected_and_scopes_disconnect_per_network() {
        let listener_btn = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_btn = listener_btn.local_addr().unwrap();
        let seen_btn_lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_btn_clone = Arc::clone(&seen_btn_lines);

        let srv_btn = tokio::spawn(async move {
            let (socket, _) = listener_btn.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(socket);
            let mut lines = BufReader::new(r).lines();

            while let Ok(Some(line)) = lines.next_line().await {
                seen_btn_clone
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(line.clone());
                if line.starts_with("USER ") {
                    w.write_all(b":irc.test 001 testusr :Welcome\r\n")
                        .await
                        .unwrap();
                    w.write_all(b":testusr!u@host JOIN :#BTN\r\n")
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                } else if line == "QUIT" {
                    break;
                }
            }
        });

        let listener_ptp = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_ptp = listener_ptp.local_addr().unwrap();
        let seen_ptp_lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_ptp_clone = Arc::clone(&seen_ptp_lines);

        let srv_ptp = tokio::spawn(async move {
            let (socket, _) = listener_ptp.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(socket);
            let mut lines = BufReader::new(r).lines();

            while let Ok(Some(line)) = lines.next_line().await {
                seen_ptp_clone
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(line.clone());
                if line.starts_with("USER ") {
                    w.write_all(b":irc.ptp 001 testusr2 :Welcome\r\n")
                        .await
                        .unwrap();
                    w.write_all(b":testusr2!u@host JOIN :#PTP\r\n")
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                } else if line == "QUIT" {
                    break;
                }
            }
        });

        let engine = RacerEngine::new(
            RacerConfig {
                listen_only: true,
                irc_networks: vec![
                    IrcNetworkConfig {
                        name: "btn".into(),
                        tracker_preset: Some("btn".into()),
                        server: "127.0.0.1".into(),
                        port: addr_btn.port(),
                        use_tls: false,
                        nick: "testusr".into(),
                        join_on_invite_only: false,
                        channels: vec!["#BTN".into()],
                        reconnect_delay_secs: 1,
                        max_reconnect_delay_secs: 2,
                        ..Default::default()
                    },
                    IrcNetworkConfig {
                        name: "ptp".into(),
                        tracker_preset: Some("ptp".into()),
                        server: "127.0.0.1".into(),
                        port: addr_ptp.port(),
                        use_tls: false,
                        nick: "testusr2".into(),
                        join_on_invite_only: false,
                        channels: vec!["#PTP".into()],
                        reconnect_delay_secs: 1,
                        max_reconnect_delay_secs: 2,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            EventBus::default(),
        );
        let engine_ref = engine.clone();
        let cancel = CancellationToken::new();
        let cancel_run = cancel.clone();
        let task = tokio::spawn(async move { engine.run(cancel_run).await });

        // Wait until both networks are connected before testing bad proof on btn.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        loop {
            let snap = engine_ref.status_snapshot();
            let nets = snap["networks"].as_array().unwrap();
            if nets.len() == 2 && nets.iter().all(|n| n["connected"] == true) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for connect"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        let err1 = engine_ref.send_irc_reply(
            "btn",
            "#BTN",
            vec!["unverified".into()],
            &[],
            EmailBridgeReplyProof {
                email_uid: 0,
                thread_id: "".into(),
                sender_email: "".into(),
            },
        );
        assert!(err1.is_err());
        assert!(engine_ref.is_network_kill_switched("btn"));
        assert!(!engine_ref.is_network_kill_switched("ptp"));
        assert!(!engine_ref.is_kill_switched());

        let _ = tokio::time::timeout(Duration::from_secs(2), srv_btn).await;
        let sent_btn = seen_btn_lines.lock().unwrap().clone();
        assert!(!sent_btn.iter().any(|l| l.starts_with("PRIVMSG #BTN")));
        assert!(sent_btn.iter().any(|l| l == "QUIT"));

        // PTP remains connected and can still receive valid email-authorized replies.
        let ok_ptp = engine_ref.send_irc_reply(
            "ptp",
            "#PTP",
            vec!["verified reply".into()],
            &[],
            EmailBridgeReplyProof {
                email_uid: 7,
                thread_id: "tid-ptp".into(),
                sender_email: "owner@example.com".into(),
            },
        );
        assert_eq!(ok_ptp, Ok(1));

        let deadline2 = tokio::time::Instant::now() + Duration::from_secs(2);
        loop {
            if seen_ptp_lines
                .lock()
                .unwrap()
                .iter()
                .any(|l| l == "PRIVMSG #PTP :verified reply")
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline2,
                "timed out waiting for PTP reply"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(3), task).await;
        let _ = tokio::time::timeout(Duration::from_secs(2), srv_ptp).await;
    }

    #[tokio::test]
    async fn channel_transcripts_capture_btn_announce_and_btn_chat() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(socket);
            let mut lines = BufReader::new(r).lines();

            while let Ok(Some(line)) = lines.next_line().await {
                if line.starts_with("USER ") {
                    w.write_all(b":irc.test 001 testusr :Welcome\r\n")
                        .await
                        .unwrap();
                    w.write_all(b":testusr!u@host JOIN :#BTN\r\n")
                        .await
                        .unwrap();
                    w.write_all(b":testusr!u@host JOIN :#BTN-Announce\r\n")
                        .await
                        .unwrap();
                    w.write_all(b":irc.test 332 testusr #BTN :Welcome to BroadcasTheNet\r\n")
                        .await
                        .unwrap();
                    w.write_all(
                        b":Barney!bot@irc.test PRIVMSG #BTN-Announce :NOW BROADCASTING! [ Show S01E01 720p WEB-DL ]\r\n",
                    )
                    .await
                    .unwrap();
                    w.write_all(b":alice!u@host PRIVMSG #BTN :hello everyone\r\n")
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                } else if line == "QUIT" {
                    break;
                }
            }
        });

        let events = EventBus::default();
        let mut rx = events.subscribe();
        let engine = RacerEngine::new(
            RacerConfig {
                listen_only: true,
                irc_networks: vec![IrcNetworkConfig {
                    name: "btn".into(),
                    tracker_preset: Some("btn".into()),
                    server: "127.0.0.1".into(),
                    port: addr.port(),
                    use_tls: false,
                    nick: "testusr".into(),
                    join_on_invite_only: false,
                    channels: vec!["#BTN-Announce".into(), "#BTN".into()],
                    announce_bot: Some("Barney".into()),
                    reconnect_delay_secs: 1,
                    max_reconnect_delay_secs: 2,
                    ..Default::default()
                }],
                ..Default::default()
            },
            events,
        );
        let engine_ref = engine.clone();
        let cancel = CancellationToken::new();
        let cancel_run = cancel.clone();
        let task = tokio::spawn(async move {
            let _ = engine.run(cancel_run).await;
        });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        loop {
            let snap = engine_ref.status_snapshot();
            let ann = snap["channel_transcripts"]["btn:#btn-announce"].as_array();
            let btn = snap["channel_transcripts"]["btn:#btn"].as_array();
            if ann.is_some_and(|a| a.iter().any(|l| l["sender"] == "Barney"))
                && btn.is_some_and(|a| {
                    a.iter().any(|l| l["kind"] == "topic")
                        && a.iter().any(|l| l["sender"] == "alice")
                })
            {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for transcripts: {snap}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        // Barney must still not emit an IrcMentioned event.
        tokio::time::sleep(Duration::from_millis(50)).await;
        while let Ok(ev) = rx.try_recv() {
            assert!(!matches!(ev, MonarrEvent::IrcMentioned { sender, .. } if sender == "Barney"));
        }

        cancel.cancel();
        let _ = task.await;
    }

    #[test]
    fn btn_irc_safety_guards_metadata_status_redaction_and_rss_work() {
        // 1. CableGuy / IRCKey / #BTN-Support guards.
        assert!(is_forbidden_irc_invite("CableGuy", "ENTER #BTN-Announce"));
        assert!(is_forbidden_irc_invite("Barney", "IDENTIFY irckey=abc123"));
        assert!(!is_forbidden_irc_invite(
            "Barney",
            "ENTER #BTN-Announce nick key"
        ));
        assert!(is_blocked_btn_autojoin_channel("#btn-support"));
        assert!(!is_blocked_btn_autojoin_channel("#BTN-Announce"));
        assert!(is_blocked_btn_reply_target("#BTN-Support"));
        assert!(is_blocked_btn_reply_target("#BTN-Announce"));

        // 2. Single-instance nick lock rejects concurrent duplicate session on same server/nick.
        let g1 = IrcNickGuard::acquire("irc.broadcasthe.net", 6697, "monarr").unwrap();
        assert!(IrcNickGuard::acquire("IRC.BROADCASthe.NET", 6697, "Monarr").is_err());
        drop(g1);
        assert!(IrcNickGuard::acquire("irc.broadcasthe.net", 6697, "monarr").is_ok());

        // 3. BTN Line 2/3 metadata + except_uploaders / dual-audio / foreign filter.
        let mut asm = BtnMultiLineAssembler::new();
        let net = IrcNetworkConfig {
            name: "btn".into(),
            tracker_preset: Some("btn".into()),
            ..Default::default()
        };
        assert!(asm
            .feed(
                &net,
                "NOW BROADCASTING! [ Dark.S01E01.1080p.WEB-DL.DDP5.1.Dual.Audio-NTb ]"
            )
            .is_empty());
        assert!(asm
            .feed(&net, "[ Title: Dark S01E01 ] [ Series: Dark ]")
            .is_empty());
        assert!(asm
            .feed(
                &net,
                "[ Episode ] [ Fasttorrent ] [ Foreign ] [ Dual Audio ] [ 1.45 GiB ] [ Uploader: BadGrp ] [ TVDB: 332179 ]"
            )
            .is_empty());
        let emitted = asm.feed(
            &net,
            "https://broadcasthe.net/torrents.php?id=100&action=download&torrentid=888999&authkey=sec&torrent_pass=tp",
        );
        assert_eq!(emitted.len(), 1);
        let meta = emitted[0].metadata.as_ref().unwrap();
        assert_eq!(meta.category.as_deref(), Some("Episode"));
        assert!(meta.fasttorrent);
        assert!(meta.foreign);
        assert!(meta.dual_audio);
        assert_eq!(meta.uploader.as_deref(), Some("BadGrp"));
        assert_eq!(meta.tvdb_id, Some(332179));

        assert!(!matches_btn_extended_filter(
            &emitted[0],
            &BtnExtendedFilter {
                except_uploaders: vec!["badgrp".into()],
                ..Default::default()
            }
        ));
        assert!(!matches_btn_extended_filter(
            &emitted[0],
            &BtnExtendedFilter {
                exclude_foreign: true,
                ..Default::default()
            }
        ));
        assert!(matches_btn_extended_filter(
            &emitted[0],
            &BtnExtendedFilter {
                require_dual_audio: true,
                fasttorrent_only: true,
                ..Default::default()
            }
        ));

        // 4. Status snapshot redacts secrets in download_url.
        let eng = RacerEngine::new(RacerConfig::default(), EventBus::default());
        let mut with_secret = emitted[0].clone();
        with_secret.download_url =
            "https://broadcasthe.net/torrents.php?action=download&id=1&authkey=top_secret_auth&torrent_pass=top_secret_pass".into();
        eng.process_announce(with_secret);
        let snap = eng.status_snapshot().to_string();
        assert!(!snap.contains("top_secret_auth"));
        assert!(!snap.contains("top_secret_pass"));

        // 5. BTN RSS Notification parser: smart dedup (allows PROPER) + authkey rotation halt.
        let mut feed = BtnRssNotificationFeed::new();
        let rss1 = r#"<rss><channel>
          <item><title>Show.S01E01.720p.WEB-DL-Grp</title><link>https://broadcasthe.net/torrents.php?action=download&amp;id=10&amp;authkey=k1&amp;torrent_pass=p1</link></item>
          <item><title>Show.S01E01.720p.HDTV-Other</title><link>https://broadcasthe.net/torrents.php?action=download&amp;id=11&amp;authkey=k1&amp;torrent_pass=p1</link></item>
          <item><title>Show.S01E01.PROPER.720p.WEB-DL-Grp</title><link>https://broadcasthe.net/torrents.php?action=download&amp;id=12&amp;authkey=k1&amp;torrent_pass=p1</link></item>
        </channel></rss>"#;
        let items = feed.parse_and_filter(rss1).unwrap();
        assert_eq!(items.len(), 2);
        assert!(items[1].is_proper_or_repack);

        let rss_rotated = r#"<rss><channel>
          <item><title>Show.S01E02.720p.WEB-DL-Grp</title><link>https://broadcasthe.net/torrents.php?action=download&amp;id=13&amp;authkey=DIFFERENT_KEY&amp;torrent_pass=p1</link></item>
        </channel></rss>"#;
        let err = feed.parse_and_filter(rss_rotated).unwrap_err();
        assert!(matches!(err, MonarrError::Policy(_)));
        assert!(feed.is_halted().is_some());
    }

    #[tokio::test]
    async fn racer_fasttorrent_categories_hot_reload_and_delay_secs() {
        let events = EventBus::default();
        let mut rx = events.subscribe();
        let cfg = RacerConfig {
            listen_only: false,
            irc_networks: vec![],
            filters: vec![RacerFilterConfig {
                name: "ft-ep".into(),
                enabled: true,
                tracker: Some("btn".into()),
                title_regex: None,
                exclude_regex: None,
                min_size_mb: None,
                max_size_mb: None,
                freeleech_only: false,
                delay_secs: 1,
                category: Some("tv".into()),
                max_grabs_per_hour: None,
                except_uploaders: Vec::new(),
                exclude_foreign: false,
                require_dual_audio: false,
                fasttorrent_only: true,
                categories: vec!["Episode".into()],
            }],
            ..Default::default()
        };
        let eng = RacerEngine::new(cfg, events);

        let non_ft = IrcAnnounce {
            tracker: "btn".into(),
            title: "Show.S01E01.1080p.WEB-DL".into(),
            download_url: "https://tracker.test/dl/1.torrent".into(),
            size_bytes: 500 * 1024 * 1024,
            is_freeleech: false,
            metadata: Some(BtnAnnounceMetadata {
                category: Some("Episode".into()),
                fasttorrent: false,
                ..Default::default()
            }),
        };
        assert!(eng.process_announce(non_ft).is_none());

        let matching = IrcAnnounce {
            tracker: "btn".into(),
            title: "Show.S01E02.1080p.WEB-DL".into(),
            download_url: "https://tracker.test/dl/2.torrent".into(),
            size_bytes: 500 * 1024 * 1024,
            is_freeleech: false,
            metadata: Some(BtnAnnounceMetadata {
                category: Some("Episode".into()),
                fasttorrent: true,
                ..Default::default()
            }),
        };
        let matched = eng.process_announce(matching).unwrap();
        assert_eq!(matched.delay_secs, 1);
        // Must NOT emit synchronously before 1s delay.
        assert!(rx.try_recv().is_err());

        let delayed_ev = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("delayed announce should emit")
            .unwrap();
        assert!(matches!(
            delayed_ev,
            MonarrEvent::ReleaseAnnounced { ref source, .. } if source == "racer:ft-ep"
        ));

        // Live hot-reload changes active filters cleanly.
        eng.set_filters(vec![RacerFilterConfig {
            name: "season-zero".into(),
            enabled: true,
            tracker: Some("btn".into()),
            title_regex: None,
            exclude_regex: None,
            min_size_mb: None,
            max_size_mb: None,
            freeleech_only: false,
            delay_secs: 0,
            category: None,
            max_grabs_per_hour: None,
            except_uploaders: Vec::new(),
            exclude_foreign: false,
            require_dual_audio: false,
            fasttorrent_only: false,
            categories: vec!["Season".into()],
        }]);
        let season = IrcAnnounce {
            tracker: "btn".into(),
            title: "Show.S02.1080p.WEB-DL".into(),
            download_url: "https://tracker.test/dl/3.torrent".into(),
            size_bytes: 2 * 1024 * 1024 * 1024,
            is_freeleech: false,
            metadata: Some(BtnAnnounceMetadata {
                category: Some("Season".into()),
                fasttorrent: false,
                ..Default::default()
            }),
        };
        let m2 = eng.process_announce(season).unwrap();
        assert_eq!(m2.filter_name, "season-zero");
        assert!(matches!(
            rx.try_recv().unwrap(),
            MonarrEvent::ReleaseAnnounced { ref source, .. } if source == "racer:season-zero"
        ));
        assert_eq!(eng.status_snapshot()["filter_count"], 1);
    }

    #[test]
    fn btn_multiline_parses_line3_size_unconditionally_and_caps_channel_history() {
        let mut asm = BtnMultiLineAssembler::new();
        let net = IrcNetworkConfig {
            name: "btn".into(),
            tracker_preset: Some("btn".into()),
            ..Default::default()
        };
        assert!(asm
            .feed(&net, "NOW BROADCASTING! [ Some.Show.S01E01.1080p ]")
            .is_empty());
        assert!(asm
            .feed(&net, "[ Title: Pilot ] [ Series: Some Show ]")
            .is_empty());
        // Line 3 lacking Uploader/TVDB/[ Episode ]/[ Season ] markers must still parse size_bytes
        assert!(asm.feed(&net, "[ 2026 ] [ 2.50 GiB ]").is_empty());
        let out = asm.feed(
            &net,
            "[ https://broadcasthe.net/torrents.php?action=download&id=881122 ]",
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].size_bytes, (2.50 * 1024.0 * 1024.0 * 1024.0) as u64);

        let mut ring = ChannelHistoryRing::default();
        for i in 0..300 {
            ring.push(format!("user_{i}"), format!("msg {i}"));
        }
        assert_eq!(ring.entries.len(), MAX_CHANNEL_HISTORY_KEYS);
        assert!(ring.snapshot("user_0").is_empty());
        assert_eq!(ring.snapshot("user_299"), vec!["msg 299".to_string()]);
    }

    #[tokio::test]
    async fn irc_invite_handler_blocks_btn_support_and_strips_control_chars() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_c = Arc::clone(&seen);

        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(socket);
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                seen_c.lock().unwrap().push(line.clone());
                if line.starts_with("USER ") {
                    w.write_all(b":irc.test 001 monarrbot :Welcome\r\n")
                        .await
                        .unwrap();
                    w.write_all(b":BroBot!b@h INVITE monarrbot :#BTN-Support\r\n")
                        .await
                        .unwrap();
                    w.write_all(b":CableGuy!c@h INVITE monarrbot :#BTN-Announce\r\n")
                        .await
                        .unwrap();
                    w.write_all(b":BroBot!b@h INVITE monarrbot :#BTN-Announce\r\n")
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                } else if line == "JOIN #BTN-Announce" {
                    break;
                }
            }
        });

        let cfg = RacerConfig {
            listen_only: true,
            irc_networks: vec![IrcNetworkConfig {
                name: "btn".into(),
                server: "127.0.0.1".into(),
                port: addr.port(),
                use_tls: false,
                nick: "monarrbot".into(),
                nickserv_password: Some(SecretString::new("pw\r\nPRIVMSG #evil :injected")),
                join_on_invite_only: true,
                channels: vec![],
                reconnect_delay_secs: 1,
                max_reconnect_delay_secs: 2,
                ..Default::default()
            }],
            ..Default::default()
        };
        let eng = RacerEngine::new(cfg, EventBus::default());
        let cancel = CancellationToken::new();
        let cancel_c = cancel.clone();
        let task = tokio::spawn(async move {
            let _ = eng.run(cancel_c).await;
        });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            if seen.lock().unwrap().iter().any(|l| l == "JOIN #BTN-Announce") {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                panic!("timed out waiting for JOIN #BTN-Announce; seen={:?}", *seen.lock().unwrap());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        cancel.cancel();
        let _ = task.await;

        let sent = seen.lock().unwrap().clone();
        assert!(!sent.iter().any(|l| l.contains("#BTN-Support")));
        assert!(!sent.iter().any(|l| l.starts_with("PRIVMSG #evil")));
        assert!(sent
            .iter()
            .any(|l| l == "PRIVMSG NickServ :IDENTIFY pwPRIVMSG #evil :injected"));
    }

    #[test]
    fn f044_rejects_non_release_notices_non_torrent_urls_and_chat_while_parsing_valid_releases() {
        let btn_net = IrcNetworkConfig {
            name: "btn".into(),
            tracker_preset: Some("btn".into()),
            ..Default::default()
        };
        let ptp_net = IrcNetworkConfig {
            name: "ptp".into(),
            tracker_preset: Some("ptp".into()),
            ..Default::default()
        };
        let generic_net = IrcNetworkConfig {
            name: "hdbits".into(),
            tracker_preset: Some("generic".into()),
            ..Default::default()
        };

        // 1. Non-release notices & non-torrent URLs must return None across BTN/PTP/generic.
        let bad_lines = [
            "NEW REQUEST! | Severance S03 | 2026 | https://broadcasthe.net/requests.php?action=view&id=1234",
            "FILLED REQUEST: Movie [2025] Freeleech https://passthepopcorn.me/requests.php?id=5678",
            "NEW COLLAGE: Sci-Fi Classics [FL] https://passthepopcorn.me/collages.php?id=99",
            "FORUM: Rules Update Freeleech https://broadcasthe.net/forums.php?action=viewthread&threadid=42",
            "Check profile https://broadcasthe.net/user.php?id=777",
            "Wiki guide https://broadcasthe.net/wiki.php?action=article&id=12",
            "Show Name | 2026 | random chat with 4-digit year and no torrent url",
            "hey everyone is freeleech active right now?",
            "check out this video https://example.com/news Freeleech",
        ];

        let mut asm = BtnMultiLineAssembler::new();
        for line in bad_lines {
            assert!(
                asm.feed(&btn_net, line).is_empty(),
                "BTN assembler should reject non-release line: {line}"
            );
            assert!(
                parse_announce_for_network(&btn_net, line).is_none(),
                "BTN parser should reject non-release line: {line}"
            );
            assert!(
                parse_announce_for_network(&ptp_net, line).is_none(),
                "PTP parser should reject non-release line: {line}"
            );
            assert!(
                parse_announce_for_network(&generic_net, line).is_none(),
                "Generic parser should reject non-release line: {line}"
            );
            assert!(
                parse_announce_body("custom", line, None).is_none(),
                "parse_announce_body should reject non-release line: {line}"
            );
        }

        // 2. Valid BTN release parses cleanly with is_freeleech = true.
        let valid_btn = "Abbott Elementary | S06E07 | Abbott.Elementary.S06E07.1080p.WEB-DL-NTb | 1.80 GiB | https://broadcasthe.net/torrents.php?id=500&torrentid=991122";
        let btn_ann = parse_announce_for_network(&btn_net, valid_btn).unwrap();
        assert_eq!(btn_ann.download_url, "irc://btn/torrent/991122");
        assert!(btn_ann.is_freeleech);

        // 3. Valid PTP releases preserve accurate is_freeleech (both true and false).
        let valid_ptp_fl = "Heat [1995] - H.264 / MKV / BluRay / 1080p - Freeleech - https://passthepopcorn.me/torrents.php?id=100&torrentid=2001 - 12.5 GiB";
        let ptp_fl = parse_announce_for_network(&ptp_net, valid_ptp_fl).unwrap();
        assert_eq!(ptp_fl.download_url, "irc://ptp/torrent/2001");
        assert!(ptp_fl.is_freeleech);

        let valid_ptp_non_fl = "Heat [1995] - H.264 / MKV / BluRay / 1080p - https://passthepopcorn.me/torrents.php?id=100&torrentid=2002 - 12.5 GiB";
        let ptp_non_fl = parse_announce_for_network(&ptp_net, valid_ptp_non_fl).unwrap();
        assert_eq!(ptp_non_fl.download_url, "irc://ptp/torrent/2002");
        assert!(!ptp_non_fl.is_freeleech);

        // 4. Known tracker networks with announce_bot = None reject random user nicks.
        assert!(!is_announce_sender_allowed(&btn_net, "alice"));
        assert!(is_announce_sender_allowed(&btn_net, "Barney"));
        assert!(!is_announce_sender_allowed(&ptp_net, "random_user"));
        assert!(is_announce_sender_allowed(&ptp_net, "Hummingbird"));
        let bhd_net = IrcNetworkConfig {
            name: "bhd".into(),
            tracker_preset: Some("bhd".into()),
            ..Default::default()
        };
        assert!(!is_announce_sender_allowed(&bhd_net, "chat_user"));
        assert!(is_announce_sender_allowed(&bhd_net, "BHD"));
    }

    #[tokio::test]
    async fn f044_live_irc_with_unset_announce_bot_ignores_user_chat_and_requests() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(socket);
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if line.starts_with("USER ") {
                    w.write_all(b":irc.test 001 monarr :Welcome\r\n").await.unwrap();
                    w.write_all(b":monarr!u@h JOIN :#BTN-Announce\r\n").await.unwrap();
                    // Random user chatting with a torrent link must be ignored when announce_bot is None.
                    w.write_all(
                        b":alice!u@h PRIVMSG #BTN-Announce :Show.S01E01.1080p | https://broadcasthe.net/torrents.php?id=1&torrentid=11111\r\n",
                    )
                    .await
                    .unwrap();
                    // Bot posting a NEW REQUEST! with requests.php must also be ignored.
                    w.write_all(
                        b":Barney!b@h PRIVMSG #BTN-Announce :NEW REQUEST! | Show S02 | 2026 | https://broadcasthe.net/requests.php?id=22222\r\n",
                    )
                    .await
                    .unwrap();
                    // Valid Barney release must pass through.
                    w.write_all(
                        b":Barney!b@h PRIVMSG #BTN-Announce :Valid.Show.S01E02.1080p.WEB-DL-NTb | 1.2 GiB | https://broadcasthe.net/torrents.php?id=2&torrentid=33333\r\n",
                    )
                    .await
                    .unwrap();
                    w.flush().await.unwrap();
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        });

        let events = EventBus::default();
        let mut rx = events.subscribe();
        let cfg = RacerConfig {
            listen_only: true,
            irc_networks: vec![IrcNetworkConfig {
                name: "btn".into(),
                tracker_preset: Some("btn".into()),
                server: "127.0.0.1".into(),
                port: addr.port(),
                use_tls: false,
                nick: "monarr".into(),
                channels: vec!["#BTN-Announce".into()],
                announce_bot: None,
                reconnect_delay_secs: 1,
                max_reconnect_delay_secs: 2,
                ..Default::default()
            }],
            ..Default::default()
        };
        let eng = RacerEngine::new(cfg, events);
        let cancel = CancellationToken::new();
        let cancel_c = cancel.clone();
        let task = tokio::spawn(async move {
            let _ = eng.run(cancel_c).await;
        });

        let ev = tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("expected valid Barney release")
            .unwrap();
        match ev {
            MonarrEvent::ReleaseAnnounced {
                title,
                download_url,
                is_freeleech,
                ..
            } => {
                assert_eq!(title, "Valid.Show.S01E02.1080p.WEB-DL-NTb");
                assert_eq!(download_url, "irc://btn/torrent/33333");
                assert!(is_freeleech);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(rx.try_recv().is_err(), "no spurious announcements should be emitted");
        cancel.cancel();
        let _ = task.await;
    }

    #[tokio::test]
    async fn sasl_waits_for_903_before_cap_end_and_handles_904_and_cap_nak() {
        use monarr_core::SecretString;

        // 1) SASL 903 flow: CAP END must ONLY be sent after 903, and JOIN after 001.
        let listener_ok = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_ok = listener_ok.local_addr().unwrap();
        let seen_ok = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_ok_clone = Arc::clone(&seen_ok);

        let srv_ok = tokio::spawn(async move {
            let (socket, _) = listener_ok.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(socket);
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                seen_ok_clone.lock().unwrap().push(line.clone());
                if line == "CAP REQ :sasl" {
                    w.write_all(b":irc.test CAP * ACK :sasl\r\n").await.unwrap();
                    w.flush().await.unwrap();
                } else if line == "AUTHENTICATE PLAIN" {
                    w.write_all(b"AUTHENTICATE +\r\n").await.unwrap();
                    w.flush().await.unwrap();
                } else if line.starts_with("AUTHENTICATE ") && line != "AUTHENTICATE PLAIN" {
                    w.write_all(b":irc.test 903 nick :SASL authentication successful\r\n")
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                } else if line == "CAP END" {
                    w.write_all(b":irc.test 001 nick :Welcome\r\n").await.unwrap();
                    w.flush().await.unwrap();
                } else if line == "QUIT" {
                    break;
                }
            }
        });

        let eng_ok = RacerEngine::new(
            RacerConfig {
                listen_only: true,
                irc_networks: vec![IrcNetworkConfig {
                    name: "sasl_ok".into(),
                    server: "127.0.0.1".into(),
                    port: addr_ok.port(),
                    use_tls: false,
                    nick: "nick".into(),
                    sasl_username: Some("u1".into()),
                    sasl_password: Some(SecretString::new("p1")),
                    join_on_invite_only: false,
                    channels: vec!["#chan".into()],
                    reconnect_delay_secs: 1,
                    max_reconnect_delay_secs: 2,
                    ..Default::default()
                }],
                ..Default::default()
            },
            EventBus::default(),
        );
        let cancel_ok = CancellationToken::new();
        let eng_ok_ref = eng_ok.clone();
        let c_ok = cancel_ok.clone();
        let t_ok = tokio::spawn(async move { eng_ok.run(c_ok).await });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            if seen_ok.lock().unwrap().iter().any(|l| l == "JOIN #chan") {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "timed out waiting for SASL 903 JOIN");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(eng_ok_ref.status_snapshot()["networks"][0]["connected"], true);
        let lines_ok = seen_ok.lock().unwrap().clone();
        let auth_pos = lines_ok
            .iter()
            .position(|l| l.starts_with("AUTHENTICATE ") && l != "AUTHENTICATE PLAIN")
            .unwrap();
        let cap_end_pos = lines_ok.iter().position(|l| l == "CAP END").unwrap();
        let join_pos = lines_ok.iter().position(|l| l == "JOIN #chan").unwrap();
        assert!(auth_pos < cap_end_pos && cap_end_pos < join_pos);
        cancel_ok.cancel();
        let _ = t_ok.await;
        let _ = srv_ok.await;

        // 2) SASL 904 fail -> disconnects without sending CAP END or JOIN.
        let listener_fail = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_fail = listener_fail.local_addr().unwrap();
        let seen_fail = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_fail_clone = Arc::clone(&seen_fail);

        let srv_fail = tokio::spawn(async move {
            let (socket, _) = listener_fail.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(socket);
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                seen_fail_clone.lock().unwrap().push(line.clone());
                if line == "CAP REQ :sasl" {
                    w.write_all(b":irc.test CAP * ACK :sasl\r\n").await.unwrap();
                    w.flush().await.unwrap();
                } else if line == "AUTHENTICATE PLAIN" {
                    w.write_all(b"AUTHENTICATE +\r\n").await.unwrap();
                    w.flush().await.unwrap();
                } else if line.starts_with("AUTHENTICATE ") && line != "AUTHENTICATE PLAIN" {
                    w.write_all(b":irc.test 904 nick :SASL authentication failed\r\n")
                        .await
                        .unwrap();
                    w.flush().await.unwrap();
                } else if line == "QUIT" {
                    break;
                }
            }
        });

        let eng_fail = RacerEngine::new(
            RacerConfig {
                listen_only: true,
                irc_networks: vec![IrcNetworkConfig {
                    name: "sasl_fail".into(),
                    server: "127.0.0.1".into(),
                    port: addr_fail.port(),
                    use_tls: false,
                    nick: "nick".into(),
                    sasl_username: Some("u1".into()),
                    sasl_password: Some(SecretString::new("bad")),
                    join_on_invite_only: false,
                    channels: vec!["#chan".into()],
                    reconnect_delay_secs: 5,
                    max_reconnect_delay_secs: 5,
                    ..Default::default()
                }],
                ..Default::default()
            },
            EventBus::default(),
        );
        let cancel_fail = CancellationToken::new();
        let eng_fail_ref = eng_fail.clone();
        let c_fail = cancel_fail.clone();
        let t_fail = tokio::spawn(async move { eng_fail.run(c_fail).await });

        let deadline2 = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            if seen_fail.lock().unwrap().iter().any(|l| l == "QUIT") {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline2, "timed out waiting for SASL 904 QUIT");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let snap_fail = eng_fail_ref.status_snapshot();
        assert!(snap_fail["networks"][0]["last_error"]
            .as_str()
            .unwrap_or("")
            .contains("904"));
        let lines_fail = seen_fail.lock().unwrap().clone();
        assert!(!lines_fail.iter().any(|l| l == "CAP END"));
        assert!(!lines_fail.iter().any(|l| l.starts_with("JOIN ")));
        cancel_fail.cancel();
        let _ = t_fail.await;
        let _ = srv_fail.await;

        // 3) CAP * NAK -> ends capability negotiation cleanly and finishes registration.
        let listener_nak = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_nak = listener_nak.local_addr().unwrap();
        let seen_nak = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen_nak_clone = Arc::clone(&seen_nak);

        let srv_nak = tokio::spawn(async move {
            let (socket, _) = listener_nak.accept().await.unwrap();
            let (r, mut w) = tokio::io::split(socket);
            let mut lines = BufReader::new(r).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                seen_nak_clone.lock().unwrap().push(line.clone());
                if line == "CAP REQ :sasl" {
                    w.write_all(b":irc.test CAP * NAK :sasl\r\n").await.unwrap();
                    w.flush().await.unwrap();
                } else if line == "CAP END" {
                    w.write_all(b":irc.test 001 nick :Welcome\r\n").await.unwrap();
                    w.flush().await.unwrap();
                } else if line == "QUIT" {
                    break;
                }
            }
        });

        let eng_nak = RacerEngine::new(
            RacerConfig {
                listen_only: true,
                irc_networks: vec![IrcNetworkConfig {
                    name: "sasl_nak".into(),
                    server: "127.0.0.1".into(),
                    port: addr_nak.port(),
                    use_tls: false,
                    nick: "nick".into(),
                    sasl_username: Some("u1".into()),
                    sasl_password: Some(SecretString::new("p1")),
                    join_on_invite_only: false,
                    channels: vec!["#chan".into()],
                    reconnect_delay_secs: 1,
                    max_reconnect_delay_secs: 2,
                    ..Default::default()
                }],
                ..Default::default()
            },
            EventBus::default(),
        );
        let cancel_nak = CancellationToken::new();
        let c_nak = cancel_nak.clone();
        let t_nak = tokio::spawn(async move { eng_nak.run(c_nak).await });

        let deadline3 = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            if seen_nak.lock().unwrap().iter().any(|l| l == "JOIN #chan") {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline3, "timed out waiting for CAP NAK JOIN");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(seen_nak.lock().unwrap().iter().any(|l| l == "CAP END"));
        cancel_nak.cancel();
        let _ = t_nak.await;
        let _ = srv_nak.await;
    }
}
