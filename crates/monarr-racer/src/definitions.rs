use monarr_core::config::IrcNetworkConfig;
use monarr_core::{IrcAnnounceLocator, MonarrError, Result, SecretString};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

pub const MAX_DEFINITIONS: usize = 64;
pub const DEFINITION_REGEX_SIZE_LIMIT: usize = 256 * 1024;
pub const MAX_MULTILINE_LINES: usize = 16;
pub const MAX_MULTILINE_LINE_BYTES: usize = 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackerSafetyProfile {
    #[default]
    Standard,
    /// Strict BTN rules: blocks `#BTN-Support`, blocks replies to `#BTN-Announce`,
    /// blocks `CableGuy`/`IRCKey`, ratio-less freeleech, zero HTML scraping.
    BtnStrict,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum AnnounceParseMode {
    #[default]
    SingleLine,
    MultiLineBlock {
        trigger_regex: String,
        #[serde(default = "default_max_lines")]
        max_lines: usize,
        #[serde(default = "default_timeout_secs")]
        timeout_secs: u64,
    },
}

fn default_max_lines() -> usize {
    4
}

fn default_timeout_secs() -> u64 {
    5
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnnouncePatternDef {
    pub name: String,
    pub regex: String,
    #[serde(default)]
    pub freeleech_default: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IrcIndexerDefinition {
    pub id: String,
    pub name: String,
    pub tracker_key: String,
    pub default_server: String,
    pub default_port: u16,
    pub default_tls: bool,
    #[serde(default)]
    pub default_channels: Vec<String>,
    #[serde(default)]
    pub announce_bots: Vec<String>,
    #[serde(default)]
    pub parse_mode: AnnounceParseMode,
    #[serde(default)]
    pub patterns: Vec<AnnouncePatternDef>,
    #[serde(default)]
    pub download_url_template: Option<String>,
    #[serde(default)]
    pub freeleech_tokens: Vec<String>,
    #[serde(default)]
    pub fasttorrent_tokens: Vec<String>,
    #[serde(default)]
    pub safety_profile: TrackerSafetyProfile,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DefinitionSummary {
    pub id: String,
    pub name: String,
    pub tracker_key: String,
    pub default_server: String,
    pub default_port: u16,
    pub default_tls: bool,
    pub default_channels: Vec<String>,
    pub announce_bots: Vec<String>,
    pub safety_profile: TrackerSafetyProfile,
    pub pattern_count: usize,
}

#[derive(Debug, Clone)]
pub struct CompiledPattern {
    pub name: String,
    pub regex: Regex,
    pub freeleech_default: bool,
}

#[derive(Debug, Clone)]
pub struct CompiledDefinition {
    pub def: IrcIndexerDefinition,
    pub trigger_regex: Option<Regex>,
    pub patterns: Vec<CompiledPattern>,
}

impl CompiledDefinition {
    pub fn compile(def: IrcIndexerDefinition) -> Result<Self> {
        let id = def.id.trim().to_ascii_lowercase();
        if id.is_empty() {
            return Err(MonarrError::Parse("definition id cannot be empty".into()));
        }
        let trigger_regex = match &def.parse_mode {
            AnnounceParseMode::SingleLine => None,
            AnnounceParseMode::MultiLineBlock {
                trigger_regex,
                max_lines,
                timeout_secs,
            } => {
                if *max_lines == 0 || *max_lines > MAX_MULTILINE_LINES {
                    return Err(MonarrError::Parse(format!(
                        "definition '{}' max_lines {} out of range 1..={}",
                        def.id, max_lines, MAX_MULTILINE_LINES
                    )));
                }
                if *timeout_secs == 0 || *timeout_secs > 10 {
                    return Err(MonarrError::Parse(format!(
                        "definition '{}' timeout_secs {} out of range 1..=10",
                        def.id, timeout_secs
                    )));
                }
                Some(compile_bounded_regex(trigger_regex)?)
            }
        };

        let mut compiled_patterns = Vec::with_capacity(def.patterns.len());
        for p in &def.patterns {
            compiled_patterns.push(CompiledPattern {
                name: p.name.clone(),
                regex: compile_bounded_regex(&p.regex)?,
                freeleech_default: p.freeleech_default,
            });
        }

        Ok(Self {
            def,
            trigger_regex,
            patterns: compiled_patterns,
        })
    }

    pub fn summary(&self) -> DefinitionSummary {
        DefinitionSummary {
            id: self.def.id.clone(),
            name: self.def.name.clone(),
            tracker_key: self.def.tracker_key.clone(),
            default_server: self.def.default_server.clone(),
            default_port: self.def.default_port,
            default_tls: self.def.default_tls,
            default_channels: self.def.default_channels.clone(),
            announce_bots: self.def.announce_bots.clone(),
            safety_profile: self.def.safety_profile,
            pattern_count: self.patterns.len(),
        }
    }

    pub fn allows_bot(&self, sender: &str) -> bool {
        if self.def.announce_bots.is_empty() {
            return true;
        }
        self.def
            .announce_bots
            .iter()
            .any(|b| b.eq_ignore_ascii_case(sender.trim()))
    }
}

pub fn compile_bounded_regex(pattern: &str) -> Result<Regex> {
    RegexBuilder::new(pattern)
        .size_limit(DEFINITION_REGEX_SIZE_LIMIT)
        .dfa_size_limit(DEFINITION_REGEX_SIZE_LIMIT)
        .build()
        .map_err(|e| MonarrError::Parse(format!("invalid or oversized regex '{pattern}': {e}")))
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnnounceMetadata {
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
    #[serde(default)]
    pub year: Option<u16>,
    #[serde(default)]
    pub season: Option<u32>,
    #[serde(default)]
    pub episode: Option<u32>,
    #[serde(default)]
    pub release_group: Option<String>,
    #[serde(default)]
    pub origin: Option<String>,
    #[serde(default)]
    pub release_type: Option<String>,
    #[serde(default)]
    pub freeleech_percent: Option<u8>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub info_hash: Option<String>,
    #[serde(default)]
    pub torrent_id: Option<String>,
    #[serde(default)]
    pub slug: Option<String>,
    #[serde(default)]
    pub imdb_id: Option<String>,
    #[serde(default)]
    pub internal: bool,
}

pub type BtnAnnounceMetadata = AnnounceMetadata;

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

/// Rich parse output separating the secret-free locator from any optional raw signed URL
/// that MUST be staged into `AnnounceSecretCache` before leaving `monarr-racer`.
#[derive(Debug, Clone)]
pub struct ParsedAnnounce {
    pub announce: IrcAnnounce,
    pub tracker_key: String,
    pub raw_secret_url: Option<SecretString>,
}

/// Strip mIRC color/bold/italic/underline/reverse/reset control codes cleanly.
pub fn strip_irc_formatting(raw: &str) -> String {
    static COLOR_RE: OnceLock<Regex> = OnceLock::new();
    let re = COLOR_RE.get_or_init(|| {
        Regex::new(r"\x03(?:\d{1,2}(?:,\d{1,2})?)?|\x04[0-9A-Fa-f]{0,6}(?:,[0-9A-Fa-f]{0,6})?|[\x02\x0f\x16\x1d\x1f]").unwrap()
    });
    re.replace_all(raw, "").into_owned()
}

pub fn parse_size_to_bytes(raw: &str) -> u64 {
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
        "kb" => 1000.0,
        _ => 1.0,
    };
    (val * mult) as u64
}

pub fn extract_torrent_id(body: &str) -> Option<String> {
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
        Regex::new(r"(?i)(?:download\.php(?:/|\?id=|\?tid=)|torrents\.php\?(?:[^&\s]*&)*id=|/torrents?/(\d+)|/torrent/(\d+))(\d+)?")
            .unwrap()
    });
    if let Some(caps) = dl_re.captures(body) {
        for idx in [1, 2, 3] {
            if let Some(m) = caps.get(idx) {
                return Some(m.as_str().to_string());
            }
        }
    }
    None
}

pub fn is_non_torrent_url(url_lower: &str) -> bool {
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

pub fn is_non_release_irc_message(clean: &str) -> bool {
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

pub fn url_contains_sensitive_params(raw_url: &str) -> bool {
    let lower = raw_url.to_ascii_lowercase();
    [
        "passkey=",
        "authkey=",
        "torrent_pass=",
        "rsskey=",
        "rss_key=",
        "apikey=",
        "api_key=",
        "token=",
        "secret=",
    ]
    .iter()
    .any(|k| lower.contains(k))
}

pub fn extract_valid_torrent_url(clean: &str) -> Option<String> {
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
            || (lower.contains("download.php")
                && (lower.contains("id=")
                    || lower.contains("tid=")
                    || lower.contains("download.php/")))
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

fn extract_release_group(title: &str) -> Option<String> {
    static GROUP_RE: OnceLock<Regex> = OnceLock::new();
    let re = GROUP_RE
        .get_or_init(|| Regex::new(r"(?i)-([A-Za-z0-9]{2,20})(?:\.[a-z0-9]{2,4})?$").unwrap());
    re.captures(title.trim())
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string())
}

fn extract_season_episode(text: &str) -> (Option<u32>, Option<u32>) {
    static SXEX_RE: OnceLock<Regex> = OnceLock::new();
    static SEASON_ONLY_RE: OnceLock<Regex> = OnceLock::new();
    let sxex = SXEX_RE.get_or_init(|| Regex::new(r"(?i)\bS(\d{1,3})E(\d{1,3})\b").unwrap());
    if let Some(caps) = sxex.captures(text) {
        let s = caps.get(1).and_then(|m| m.as_str().parse::<u32>().ok());
        let e = caps.get(2).and_then(|m| m.as_str().parse::<u32>().ok());
        return (s, e);
    }
    let season_only = SEASON_ONLY_RE.get_or_init(|| Regex::new(r"(?i)\bS(\d{1,3})\b").unwrap());
    if let Some(caps) = season_only.captures(text) {
        let s = caps.get(1).and_then(|m| m.as_str().parse::<u32>().ok());
        return (s, None);
    }
    (None, None)
}

fn extract_year(text: &str) -> Option<u16> {
    static YEAR_RE: OnceLock<Regex> = OnceLock::new();
    let re = YEAR_RE.get_or_init(|| Regex::new(r"\b(19\d{2}|20\d{2})\b").unwrap());
    re.captures(text)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<u16>().ok())
}

fn extract_info_hash(text: &str) -> Option<String> {
    static IH_RE: OnceLock<Regex> = OnceLock::new();
    let re = IH_RE.get_or_init(|| Regex::new(r"\b([0-9a-fA-F]{40})\b").unwrap());
    re.captures(text)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_ascii_lowercase())
}

pub(crate) fn contains_delimited_token(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let nlen = needle.len();
    let mut from = 0;
    while from + nlen <= bytes.len() {
        let Some(rel) = haystack[from..].find(needle) else {
            break;
        };
        let start = from + rel;
        let end = start + nlen;
        let left_ok = start == 0
            || haystack[..start]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric());
        let right_ok = end == bytes.len()
            || haystack[end..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_ascii_alphanumeric());
        if left_ok && right_ok {
            return true;
        }
        from = start + haystack[start..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

/// Look for a tracker flag in an announce whose release title is already cut out: "FLUX" or
/// "Free.Guy" is part of a name, not a freeleech flag. URLs can repeat the title as a slug.
fn has_freeleech_token(announce_without_title: &str, tokens: &[String]) -> bool {
    static URL_RE: OnceLock<Regex> = OnceLock::new();
    let url_re = URL_RE.get_or_init(|| Regex::new(r"https?://\S+").unwrap());
    let low = url_re
        .replace_all(announce_without_title, " ")
        .to_ascii_lowercase();
    tokens
        .iter()
        .any(|t| contains_delimited_token(&low, &t.to_ascii_lowercase()))
}

fn contains_structured_flag(low: &str, token: &str) -> bool {
    let bytes = low.as_bytes();
    let nlen = token.len();
    let mut from = 0;
    while from + nlen <= bytes.len() {
        let Some(rel) = low[from..].find(token) else {
            break;
        };
        let start = from + rel;
        let end = start + nlen;
        let left_trimmed = low[..start].trim_end();
        let right_trimmed = low[end..].trim_start();
        let left_delim = left_trimmed.chars().next_back();
        let right_delim = right_trimmed.chars().next();
        let left_ok = matches!(left_delim, Some('[' | '|' | '/' | '(' | ',' | ':'));
        let right_ok = matches!(right_delim, Some(']' | '|' | '/' | ')' | ',' | ':'));
        let word_bounded_left = start == 0
            || low[..start]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric());
        let word_bounded_right = end == bytes.len()
            || low[end..]
                .chars()
                .next()
                .is_none_or(|c| !c.is_ascii_alphanumeric());
        if word_bounded_left && word_bounded_right && (left_ok || right_ok) {
            return true;
        }
        from = start + low[start..].chars().next().map_or(1, char::len_utf8);
    }
    false
}

fn contains_web_source_token(low: &str) -> bool {
    if contains_structured_flag(low, "web") {
        return true;
    }
    const PREV_RES_TOKENS: &[&str] = &["2160p", "1080p", "1080i", "720p", "576p", "480p", "sd"];
    const NEXT_CODEC_TOKENS: &[&str] = &[
        "h.264", "h264", "x264", "h.265", "h265", "x265", "hevc", "av1", "xvid", "aac", "ddp",
        "dd5", "ac3", "flac", "mp3", "dts",
    ];
    let bytes = low.as_bytes();
    let nlen = 3;
    let mut from = 0;
    while from + nlen <= bytes.len() {
        let Some(rel) = low[from..].find("web") else {
            break;
        };
        let start = from + rel;
        let end = start + nlen;
        let prev = low[..start].chars().next_back();
        let next = low[end..].chars().next();
        if matches!(prev, Some('.' | '-' | ' ')) && matches!(next, Some('.' | '-' | ' ')) {
            let before_tok = low[..start.saturating_sub(1)]
                .rsplit(['.', '-', ' ', '[', '|', '/'])
                .next()
                .unwrap_or("");
            let after_slice = low[end.saturating_add(1)..].trim_start();
            let prev_ok = PREV_RES_TOKENS.contains(&before_tok);
            let next_ok = NEXT_CODEC_TOKENS.iter().any(|tok| {
                after_slice.starts_with(tok)
                    && after_slice[tok.len()..]
                        .chars()
                        .next()
                        .is_none_or(|c| !c.is_ascii_alphanumeric())
            });
            if prev_ok || next_ok {
                return true;
            }
        }
        from = start + 1;
    }
    false
}

pub fn enrich_announce_metadata(meta: &mut AnnounceMetadata, text: &str) {
    let low = text.to_ascii_lowercase();
    if meta.category.is_none() {
        if low.contains("[ episode ]")
            || low.contains(" | episode |")
            || low.starts_with("episode ")
        {
            meta.category = Some("Episode".to_string());
        } else if low.contains("[ season ]")
            || low.contains(" | season |")
            || low.starts_with("season ")
        {
            meta.category = Some("Season".to_string());
        }
    }
    if contains_delimited_token(&low, "fasttorrent") {
        meta.fasttorrent = true;
    }
    if contains_structured_flag(&low, "foreign") {
        meta.foreign = true;
    }
    if contains_delimited_token(&low, "dual audio")
        || contains_delimited_token(&low, "dual-audio")
        || contains_delimited_token(&low, "dualaudio")
    {
        meta.dual_audio = true;
    }
    if contains_delimited_token(&low, "internal") {
        meta.internal = true;
        if meta.origin.is_none() {
            meta.origin = Some("INTERNAL".to_string());
        }
    }
    if meta.origin.is_none() {
        if contains_structured_flag(&low, "scene") {
            meta.origin = Some("SCENE".to_string());
        } else if contains_structured_flag(&low, "p2p") {
            meta.origin = Some("P2P".to_string());
        }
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
    for res in ["2160p", "1080p", "1080i", "720p", "576p", "480p"] {
        if contains_delimited_token(&low, res) && meta.resolution.is_none() {
            meta.resolution = Some(res.to_string());
        }
    }
    for src in [
        "web-dl", "webdl", "webrip", "hdtv", "bluray", "bdrip", "remux", "dvdrip", "web",
    ] {
        let matched = if src == "web" {
            contains_web_source_token(&low)
        } else {
            contains_delimited_token(&low, src)
        };
        if matched && meta.source.is_none() {
            meta.source = Some(src.to_string());
        }
    }
    for codec in [
        "h.265", "x265", "hevc", "h.264", "x264", "av1", "xvid", "flac", "mp3", "aac",
    ] {
        if contains_delimited_token(&low, codec) && meta.codec.is_none() {
            meta.codec = Some(codec.to_string());
        }
    }
    for cont in ["mkv", "mp4", "avi", "m2ts", "flac", "mp3"] {
        if contains_delimited_token(&low, cont) && meta.container.is_none() {
            meta.container = Some(cont.to_string());
        }
    }
    if meta.year.is_none() {
        meta.year = extract_year(text);
    }
    if meta.season.is_none() && meta.episode.is_none() {
        let (s, e) = extract_season_episode(text);
        meta.season = s;
        meta.episode = e;
    }
    if meta.info_hash.is_none() {
        meta.info_hash = extract_info_hash(text);
    }
    if meta.release_group.is_none() {
        if let Some(ref rt) = meta.release_title {
            meta.release_group = extract_release_group(rt);
        }
    }
}

/// Embedded tracker family definitions (14 families, JSON compiled into binary).
const EMBEDDED_DEFINITIONS_JSON: &[&str] = &[
    r##"{
      "id": "btn",
      "name": "BroadcasTheNet (BTN)",
      "tracker_key": "btn",
      "default_server": "irc.broadcasthe.net",
      "default_port": 6697,
      "default_tls": true,
      "default_channels": ["#BTN-Announce"],
      "announce_bots": ["Barney", "BroBot"],
      "parse_mode": {
        "mode": "multi_line_block",
        "trigger_regex": "(?i)^NOW BROADCASTING!\\s*\\[\\s*(?P<title>.+?)\\s*\\]$",
        "max_lines": 4,
        "timeout_secs": 5
      },
      "patterns": [
        {
          "name": "btn-single-line",
          "regex": "(?i)^(?P<series>[^|]+?)\\s*\\|\\s*(?P<title>[^|]+?)\\s*\\|\\s*(?P<size>\\d+(?:\\.\\d+)?\\s*(?:TiB|TB|GiB|GB|MiB|MB|KiB|KB))\\s*\\|\\s*(?P<download_url>https?://\\S*torrents\\.php\\S+)",
          "freeleech_default": true
        }
      ],
      "download_url_template": null,
      "freeleech_tokens": ["freeleech", "fl"],
      "fasttorrent_tokens": ["fasttorrent"],
      "safety_profile": "btn_strict"
    }"##,
    r##"{
      "id": "ptp",
      "name": "PassThePopcorn (PTP)",
      "tracker_key": "ptp",
      "default_server": "irc.passthepopcorn.me",
      "default_port": 7000,
      "default_tls": true,
      "default_channels": ["#ptp-announce"],
      "announce_bots": ["Hummingbird"],
      "parse_mode": { "mode": "single_line" },
      "patterns": [
        {
          "name": "ptp-hummingbird",
          "regex": "(?i)^(?P<title>.+?)\\s*-\\s*(?P<download_url>https?://\\S*torrents\\.php\\S*torrentid=(?P<torrent_id>\\d+)\\S*)\\s*(?:-\\s*(?P<size>\\d+(?:\\.\\d+)?\\s*(?:TiB|TB|GiB|GB|MiB|MB)))?",
          "freeleech_default": false
        }
      ],
      "download_url_template": "https://passthepopcorn.me/torrents.php?action=download&id={id}&authkey={authkey}&torrent_pass={passkey}",
      "freeleech_tokens": ["freeleech", "fl"],
      "fasttorrent_tokens": [],
      "safety_profile": "standard"
    }"##,
    r##"{
      "id": "hdbits",
      "name": "HDBits",
      "tracker_key": "hdbits",
      "default_server": "irc.hdbits.org",
      "default_port": 6697,
      "default_tls": true,
      "default_channels": ["#announce"],
      "announce_bots": ["HDBits", "Announce"],
      "parse_mode": { "mode": "single_line" },
      "patterns": [
        {
          "name": "hdbits-announce",
          "regex": "(?i)^(?:NEW\\s*:?\\s*)?(?P<title>.+?)\\s*(?:\\[(?P<category>[^\\]]+)\\])?\\s*(?:-|\\|)\\s*(?P<size>\\d+(?:\\.\\d+)?\\s*(?:TiB|TB|GiB|GB|MiB|MB))\\s*(?:-|\\|)\\s*(?P<download_url>https?://hdbits\\.org/(?:download|details)\\.php\\?\\S*id=(?P<torrent_id>\\d+)\\S*)",
          "freeleech_default": false
        }
      ],
      "download_url_template": "https://hdbits.org/download.php?id={id}&passkey={passkey}",
      "freeleech_tokens": ["freeleech", "100% fl", "fl"],
      "fasttorrent_tokens": ["internal"],
      "safety_profile": "standard"
    }"##,
    r##"{
      "id": "bhd",
      "name": "BeyondHD",
      "tracker_key": "bhd",
      "default_server": "irc.beyond-hd.me",
      "default_port": 6697,
      "default_tls": true,
      "default_channels": ["#announce"],
      "announce_bots": ["BHD", "BeyondHD", "Announce"],
      "parse_mode": { "mode": "single_line" },
      "patterns": [
        {
          "name": "bhd-announce",
          "regex": "(?i)^\\[?(?P<category>Movies|TV|[^\\]\\|]+)\\]?\\s*(?:-|\\|)\\s*(?P<title>.+?)\\s*(?:-|\\|)\\s*(?P<size>\\d+(?:\\.\\d+)?\\s*(?:TiB|TB|GiB|GB|MiB|MB))\\s*(?:-|\\|)\\s*(?P<download_url>https?://beyond-hd\\.me/torrents/(?P<slug>[^.\\s]+)\\.(?P<torrent_id>\\d+)\\S*)",
          "freeleech_default": false
        }
      ],
      "download_url_template": "https://beyond-hd.me/torrent/download/{slug}.{id}.{rsskey}",
      "freeleech_tokens": ["freeleech", "100% fl", "promo", "fl"],
      "fasttorrent_tokens": ["internal"],
      "safety_profile": "standard"
    }"##,
    r##"{
      "id": "filelist",
      "name": "FileList",
      "tracker_key": "filelist",
      "default_server": "irc.filelist.io",
      "default_port": 6697,
      "default_tls": true,
      "default_channels": ["#announce"],
      "announce_bots": ["FileList", "FLBot", "Announce"],
      "parse_mode": { "mode": "single_line" },
      "patterns": [
        {
          "name": "filelist-announce",
          "regex": "(?i)^(?:NEW\\s+)?\\[(?P<category>[^\\]]+)\\]\\s*(?P<title>.+?)\\s*(?:-|\\|)\\s*(?P<size>\\d+(?:\\.\\d+)?\\s*(?:TiB|TB|GiB|GB|MiB|MB))\\s*(?:-|\\|)\\s*(?P<download_url>https?://filelist\\.io/(?:details|download)\\.php\\?id=(?P<torrent_id>\\d+)\\S*)(?:\\s*(?:-|\\|)\\s*Uploader:\\s*(?P<uploader>[^|\\s]+))?",
          "freeleech_default": false
        }
      ],
      "download_url_template": "https://filelist.io/download.php?id={id}&passkey={passkey}",
      "freeleech_tokens": ["freeleech", "free", "fl"],
      "fasttorrent_tokens": ["internal"],
      "safety_profile": "standard"
    }"##,
    r##"{
      "id": "torrentleech",
      "name": "TorrentLeech",
      "tracker_key": "torrentleech",
      "default_server": "irc.torrentleech.org",
      "default_port": 7011,
      "default_tls": true,
      "default_channels": ["#tlannounces"],
      "announce_bots": ["_Announcer_", "TorrentLeech", "TL"],
      "parse_mode": { "mode": "single_line" },
      "patterns": [
        {
          "name": "tl-new-torrent",
          "regex": "(?i)^New Torrent Announcement:\\s*<(?P<category>[^>]+)>\\s*Name:'(?P<title>[^']+)'\\s*uploaded by\\s*'(?P<uploader>[^']+)'\\s*(?:freeleech\\s*-\\s*)?(?:-\\s*)?(?P<download_url>https?://(?:www\\.)?torrentleech\\.org/torrent/(?P<torrent_id>\\d+)\\S*)(?:\\s*-\\s*Size:\\s*(?P<size>\\d+(?:\\.\\d+)?\\s*(?:TiB|TB|GiB|GB|MiB|MB|KiB|KB)))?",
          "freeleech_default": false
        }
      ],
      "download_url_template": "https://www.torrentleech.org/rss/download/{id}/{rsskey}/{slug}.torrent",
      "freeleech_tokens": ["freeleech", "fl"],
      "fasttorrent_tokens": ["internal"],
      "safety_profile": "standard"
    }"##,
    r##"{
      "id": "ipt",
      "name": "IPTorrents",
      "tracker_key": "ipt",
      "default_server": "irc.iptorrents.com",
      "default_port": 6697,
      "default_tls": true,
      "default_channels": ["#ipt.announce"],
      "announce_bots": ["IPT", "IPTorrents", "Announce"],
      "parse_mode": { "mode": "single_line" },
      "patterns": [
        {
          "name": "ipt-new",
          "regex": "(?i)^New\\s+\\[(?P<category>[^\\]]+)\\]\\s*(?P<title>.+?)\\s*-\\s*(?P<size>\\d+(?:\\.\\d+)?\\s*(?:TiB|TB|GiB|GB|MiB|MB|KiB|KB))\\s*-\\s*(?P<download_url>https?://iptorrents\\.com/(?:t/|details\\.php\\?id=|download\\.php/)(?P<torrent_id>\\d+)\\S*)(?:\\s*-\\s*(?P<flags>.+))?$",
          "freeleech_default": false
        }
      ],
      "download_url_template": "https://iptorrents.com/download.php/{id}/{slug}.torrent?torrent_pass={passkey}",
      "freeleech_tokens": ["freeleech", "fl"],
      "fasttorrent_tokens": [],
      "safety_profile": "standard"
    }"##,
    r##"{
      "id": "hdt",
      "name": "HD-Torrents",
      "tracker_key": "hdt",
      "default_server": "irc.hd-torrents.org",
      "default_port": 6697,
      "default_tls": true,
      "default_channels": ["#HDT-Announce"],
      "announce_bots": ["HD-Torrents", "HDT", "HDTBot"],
      "parse_mode": { "mode": "single_line" },
      "patterns": [
        {
          "name": "hdt-announce",
          "regex": "(?i)^\\[(?P<category>[^\\]]+)\\]\\s*(?P<title>.+?)\\s*\\[(?P<size>\\d+(?:\\.\\d+)?\\s*(?:TiB|TB|GiB|GB|MiB|MB))\\]\\s*(?:\\[(?P<flags>[^\\]]+)\\]\\s*)?(?P<download_url>https?://hd-torrents\\.org/(?:details|download)\\.php\\?id=(?P<torrent_id>[0-9a-fA-F]+)\\S*)",
          "freeleech_default": false
        }
      ],
      "download_url_template": "https://hd-torrents.org/download.php?id={id}&passkey={passkey}",
      "freeleech_tokens": ["free", "freeleech", "fl"],
      "fasttorrent_tokens": ["internal"],
      "safety_profile": "standard"
    }"##,
    r##"{
      "id": "red",
      "name": "Redacted (RED)",
      "tracker_key": "red",
      "default_server": "irc.scratch-network.net",
      "default_port": 6697,
      "default_tls": true,
      "default_channels": ["#red-announce"],
      "announce_bots": ["Drone", "RED", "Announce"],
      "parse_mode": { "mode": "single_line" },
      "patterns": [
        {
          "name": "red-gazelle",
          "regex": "(?i)^TORRENT:\\s*(?P<title>.+?)\\s*-\\s*(?P<tags>[^-]+?)\\s*-\\s*(?P<download_url>https?://redacted\\.sh/torrents\\.php\\?(?:[^\\s]*&)?torrentid=(?P<torrent_id>\\d+)\\S*)(?:\\s*(?:-|\\|)\\s*(?P<size>\\d+(?:\\.\\d+)?\\s*(?:GiB|GB|MiB|MB|KiB|KB)))?",
          "freeleech_default": false
        }
      ],
      "download_url_template": "https://redacted.sh/torrents.php?action=download&id={id}&authkey={authkey}&torrent_pass={passkey}",
      "freeleech_tokens": ["freeleech", "neutral leech", "fl"],
      "fasttorrent_tokens": [],
      "safety_profile": "standard"
    }"##,
    r##"{
      "id": "ops",
      "name": "Orpheus (OPS)",
      "tracker_key": "ops",
      "default_server": "irc.orpheus.network",
      "default_port": 7000,
      "default_tls": true,
      "default_channels": ["#announce"],
      "announce_bots": ["OPS", "Orpheus", "Apollo"],
      "parse_mode": { "mode": "single_line" },
      "patterns": [
        {
          "name": "ops-gazelle",
          "regex": "(?i)^TORRENT:\\s*(?P<title>.+?)\\s*-\\s*(?P<tags>[^-]+?)\\s*-\\s*(?P<download_url>https?://orpheus\\.network/torrents\\.php\\?(?:[^\\s]*&)?torrentid=(?P<torrent_id>\\d+)\\S*)(?:\\s*(?:-|\\|)\\s*(?P<size>\\d+(?:\\.\\d+)?\\s*(?:GiB|GB|MiB|MB|KiB|KB)))?",
          "freeleech_default": false
        }
      ],
      "download_url_template": "https://orpheus.network/torrents.php?action=download&id={id}&authkey={authkey}&torrent_pass={passkey}",
      "freeleech_tokens": ["freeleech", "fl"],
      "fasttorrent_tokens": [],
      "safety_profile": "standard"
    }"##,
    r##"{
      "id": "animebytes",
      "name": "AnimeBytes",
      "tracker_key": "animebytes",
      "default_server": "irc.animebytes.tv",
      "default_port": 6697,
      "default_tls": true,
      "default_channels": ["#ab-announce"],
      "announce_bots": ["Kuno", "AnimeBytes", "AB"],
      "parse_mode": { "mode": "single_line" },
      "patterns": [
        {
          "name": "ab-announce",
          "regex": "(?i)^New Torrent:\\s*(?P<title>.+?)\\s*\\[(?P<category>[^\\]]+)\\]\\s*(?:-|\\|)\\s*(?P<size>\\d+(?:\\.\\d+)?\\s*(?:TiB|TB|GiB|GB|MiB|MB))\\s*(?:-|\\|)\\s*(?P<download_url>https?://animebytes\\.tv/torrent/(?P<torrent_id>\\d+)/download\\S*|https?://animebytes\\.tv/torrents\\.php\\?id=\\d+&torrentid=(?P<torrent_id2>\\d+)\\S*)",
          "freeleech_default": false
        }
      ],
      "download_url_template": "https://animebytes.tv/torrent/{id}/download/{passkey}",
      "freeleech_tokens": ["freeleech", "fl"],
      "fasttorrent_tokens": [],
      "safety_profile": "standard"
    }"##,
    r##"{
      "id": "unit3d",
      "name": "UNIT3D (BLU / Aither / LST / FearNoPeer)",
      "tracker_key": "unit3d",
      "default_server": "irc.blutopia.cc",
      "default_port": 6697,
      "default_tls": true,
      "default_channels": ["#announce"],
      "announce_bots": ["Announce", "BLU", "Aither", "LST"],
      "parse_mode": { "mode": "single_line" },
      "patterns": [
        {
          "name": "unit3d-announce",
          "regex": "(?i)^\\[(?P<category>[^\\]]+)\\]\\s*(?P<title>.+?)\\s*\\|\\s*(?P<size>\\d+(?:\\.\\d+)?\\s*(?:TiB|TB|GiB|GB|MiB|MB))\\s*\\|\\s*(?P<download_url>https?://\\S+/torrents/(?P<torrent_id>\\d+)\\S*)(?:\\s*\\|\\s*Uploader:\\s*(?P<uploader>[^|\\s]+))?",
          "freeleech_default": false
        }
      ],
      "download_url_template": null,
      "freeleech_tokens": ["100% freeleech", "freeleech", "fl"],
      "fasttorrent_tokens": ["internal"],
      "safety_profile": "standard"
    }"##,
    r##"{
      "id": "avistaz",
      "name": "AvistaZ / CinemaZ / ExoticaZ",
      "tracker_key": "avistaz",
      "default_server": "irc.avistaz.to",
      "default_port": 6697,
      "default_tls": true,
      "default_channels": ["#announce"],
      "announce_bots": ["AvistaZ", "CinemaZ", "ExoticaZ", "Announce"],
      "parse_mode": { "mode": "single_line" },
      "patterns": [
        {
          "name": "avistaz-announce",
          "regex": "(?i)^\\[(?P<category>[^\\]]+)\\]\\s*(?P<title>.+?)\\s*-\\s*(?P<size>\\d+(?:\\.\\d+)?\\s*(?:TiB|TB|GiB|GB|MiB|MB))\\s*-\\s*(?P<download_url>https?://(?:avistaz|cinemaz|exoticaz)\\.to/torrent/(?P<torrent_id>\\d+)\\S*)",
          "freeleech_default": false
        }
      ],
      "download_url_template": "https://avistaz.to/download/torrent/{id}?passkey={passkey}",
      "freeleech_tokens": ["freeleech", "fl"],
      "fasttorrent_tokens": [],
      "safety_profile": "standard"
    }"##,
    r##"{
      "id": "generic",
      "name": "Generic Private Tracker",
      "tracker_key": "generic",
      "default_server": "",
      "default_port": 6697,
      "default_tls": true,
      "default_channels": [],
      "announce_bots": [],
      "parse_mode": { "mode": "single_line" },
      "patterns": [],
      "download_url_template": null,
      "freeleech_tokens": ["freeleech", "fl"],
      "fasttorrent_tokens": ["fasttorrent"],
      "safety_profile": "standard"
    }"##,
];

#[derive(Debug, Clone)]
pub struct DefinitionRegistry {
    defs: HashMap<String, CompiledDefinition>,
    order: Vec<String>,
}

impl Default for DefinitionRegistry {
    fn default() -> Self {
        Self::with_embedded()
    }
}

impl DefinitionRegistry {
    pub fn with_embedded() -> Self {
        let mut reg = Self {
            defs: HashMap::new(),
            order: Vec::new(),
        };
        for raw in EMBEDDED_DEFINITIONS_JSON {
            if let Ok(def) = serde_json::from_str::<IrcIndexerDefinition>(raw) {
                let _ = reg.upsert(def);
            }
        }
        reg
    }

    pub fn load_custom_dir(&mut self, dir: &Path) -> Result<usize> {
        if !dir.exists() {
            return Ok(0);
        }
        let mut loaded = 0usize;
        let entries = std::fs::read_dir(dir)?;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let content = std::fs::read_to_string(&path)?;
            if content.len() > 256 * 1024 {
                return Err(MonarrError::Parse(format!(
                    "definition file {} exceeds 256 KiB cap",
                    path.display()
                )));
            }
            let def: IrcIndexerDefinition = serde_json::from_str(&content).map_err(|e| {
                MonarrError::Parse(format!("parse definition {}: {e}", path.display()))
            })?;
            self.upsert(def)?;
            loaded += 1;
        }
        Ok(loaded)
    }

    pub fn upsert(&mut self, mut def: IrcIndexerDefinition) -> Result<()> {
        def.id = def.id.trim().to_ascii_lowercase();
        def.tracker_key = def.tracker_key.trim().to_ascii_lowercase();
        if !self.defs.contains_key(&def.id) && self.defs.len() >= MAX_DEFINITIONS {
            return Err(MonarrError::Policy(format!(
                "definition limit ({MAX_DEFINITIONS}) reached"
            )));
        }
        let compiled = CompiledDefinition::compile(def.clone())?;
        if !self.defs.contains_key(&def.id) {
            self.order.push(def.id.clone());
        }
        self.defs.insert(def.id, compiled);
        Ok(())
    }

    pub fn get(&self, id: &str) -> Option<&CompiledDefinition> {
        let key = id.trim().to_ascii_lowercase();
        self.defs
            .get(&key)
            .or_else(|| self.find_by_tracker_key(&key))
    }

    pub fn find_by_tracker_key(&self, tracker_key: &str) -> Option<&CompiledDefinition> {
        let low = tracker_key.trim().to_ascii_lowercase();
        let normalized = match low.as_str() {
            "broadcasthenet" => "btn",
            "passthepopcorn" => "ptp",
            "hdb" => "hdbits",
            "beyondhd" => "bhd",
            "tl" => "torrentleech",
            "iptorrents" => "ipt",
            "hd-torrents" => "hdt",
            "redacted" => "red",
            "orpheus" => "ops",
            "ab" => "animebytes",
            "blu" | "aither" | "lst" | "fearnopeer" => "unit3d",
            "cinemaz" | "exoticaz" => "avistaz",
            other => other,
        };
        self.defs
            .values()
            .find(|c| c.def.id == normalized || c.def.tracker_key.eq_ignore_ascii_case(normalized))
    }

    pub fn list_summaries(&self) -> Vec<DefinitionSummary> {
        self.order
            .iter()
            .filter_map(|id| self.defs.get(id).map(CompiledDefinition::summary))
            .collect()
    }

    pub fn len(&self) -> usize {
        self.defs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.defs.is_empty()
    }
}

pub fn shared_definitions() -> &'static DefinitionRegistry {
    static REG: OnceLock<DefinitionRegistry> = OnceLock::new();
    REG.get_or_init(DefinitionRegistry::with_embedded)
}

#[derive(Debug, Clone)]
struct PendingBlock {
    tracker_label: String,
    tracker_key: String,
    channel: String,
    sender: String,
    lines: Vec<String>,
    title: String,
    size_bytes: u64,
    metadata: AnnounceMetadata,
    started_at: Instant,
    max_lines: usize,
    timeout: Duration,
}

/// Generalized bounded multi-line block assembler (up to 16 lines, 1 KiB/line).
/// Supports BTN's 4-line Barney format as well as any declarative `MultiLineBlock` definition.
#[derive(Debug, Default)]
pub struct MultiLineAssembler {
    pending: Option<PendingBlock>,
}

impl MultiLineAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    pub fn pending_origin(&self) -> Option<(&str, &str)> {
        self.pending
            .as_ref()
            .map(|p| (p.channel.as_str(), p.sender.as_str()))
    }

    pub fn pending_deadline(&self) -> Option<Instant> {
        self.pending.as_ref().map(|p| p.started_at + p.timeout)
    }

    pub fn set_pending_origin_if_unset(&mut self, channel: &str, sender: &str) {
        if let Some(ref mut p) = self.pending {
            if p.channel.is_empty() {
                p.channel = channel.to_string();
            }
            if p.sender.is_empty() {
                p.sender = sender.to_string();
            }
        }
    }

    pub fn flush_stale(&mut self, max_age: Duration) -> Option<ParsedAnnounce> {
        self.flush_stale_with_origin(max_age).map(|(_, _, p)| p)
    }

    pub fn flush_stale_with_origin(
        &mut self,
        max_age: Duration,
    ) -> Option<(String, String, ParsedAnnounce)> {
        let is_stale = self
            .pending
            .as_ref()
            .is_some_and(|p| p.started_at.elapsed() >= max_age.min(p.timeout));
        if !is_stale {
            return None;
        }
        self.pending.take().map(|p| {
            let chan = if p.channel.is_empty() {
                "#announce".to_string()
            } else {
                p.channel
            };
            let sender = if p.sender.is_empty() {
                "bot".to_string()
            } else {
                p.sender
            };
            let download_url = format!("irc://{}/announce", p.tracker_key);
            (
                chan,
                sender,
                ParsedAnnounce {
                    announce: IrcAnnounce {
                        tracker: p.tracker_label,
                        title: p.title,
                        download_url,
                        size_bytes: p.size_bytes,
                        is_freeleech: p.tracker_key == "btn",
                        metadata: Some(p.metadata),
                    },
                    tracker_key: p.tracker_key,
                    raw_secret_url: None,
                },
            )
        })
    }

    pub fn feed_with_definition(
        &mut self,
        net: &IrcNetworkConfig,
        def: Option<&CompiledDefinition>,
        raw_body: &str,
    ) -> Vec<ParsedAnnounce> {
        let clean_owned = strip_irc_formatting(raw_body);
        let clean_sliced = if clean_owned.len() > MAX_MULTILINE_LINE_BYTES {
            let mut end = MAX_MULTILINE_LINE_BYTES;
            while end > 0 && !clean_owned.is_char_boundary(end) {
                end -= 1;
            }
            &clean_owned[..end]
        } else {
            clean_owned.as_str()
        };
        let clean = clean_sliced.trim();
        if clean.is_empty() {
            return Vec::new();
        }

        let is_btn = net.announce_regex.is_none()
            && (net
                .tracker_preset
                .as_deref()
                .is_some_and(|p| p.trim().eq_ignore_ascii_case("btn"))
                || def.is_some_and(|d| d.def.tracker_key == "btn"));

        if is_btn {
            return self.feed_btn_block(&net.name, clean);
        }

        if let Some(d) = def {
            if let (
                Some(trigger_re),
                AnnounceParseMode::MultiLineBlock {
                    max_lines,
                    timeout_secs,
                    ..
                },
            ) = (&d.trigger_regex, &d.def.parse_mode)
            {
                return self.feed_generic_block(
                    &net.name,
                    d,
                    trigger_re,
                    (*max_lines).min(MAX_MULTILINE_LINES),
                    Duration::from_secs((*timeout_secs).clamp(1, 10)),
                    clean,
                );
            }
        }

        parse_announce_for_network_with_def(net, def, raw_body)
            .into_iter()
            .collect()
    }

    fn feed_generic_block(
        &mut self,
        tracker_label: &str,
        def: &CompiledDefinition,
        trigger_re: &Regex,
        max_lines: usize,
        timeout: Duration,
        clean: &str,
    ) -> Vec<ParsedAnnounce> {
        let mut out = Vec::new();
        if let Some(caps) = trigger_re.captures(clean) {
            if let Some(prev) = self.pending.take() {
                let joined = prev.lines.join(" | ");
                if let Some(parsed) = parse_with_compiled_definition(tracker_label, def, &joined) {
                    out.push(parsed);
                }
            }
            let title = caps
                .name("title")
                .map(|m| m.as_str().trim().to_string())
                .unwrap_or_default();
            let mut meta = AnnounceMetadata::default();
            enrich_announce_metadata(&mut meta, clean);
            self.pending = Some(PendingBlock {
                tracker_label: tracker_label.to_string(),
                tracker_key: def.def.tracker_key.clone(),
                channel: String::new(),
                sender: String::new(),
                lines: vec![clean.to_string()],
                title,
                size_bytes: parse_size_to_bytes(clean),
                metadata: meta,
                started_at: Instant::now(),
                max_lines,
                timeout,
            });
            return out;
        }

        if let Some(mut pending) = self.pending.take() {
            pending.lines.push(clean.to_string());
            enrich_announce_metadata(&mut pending.metadata, clean);
            let sz = parse_size_to_bytes(clean);
            if sz > 0 {
                pending.size_bytes = sz;
            }
            if !is_non_release_irc_message(clean) {
                if let Some(id) = extract_torrent_id(clean) {
                    let finished = pending;
                    let title = if finished.title.is_empty() {
                        finished.lines.first().cloned().unwrap_or_default()
                    } else {
                        finished.title
                    };
                    let mut meta = finished.metadata;
                    meta.torrent_id = Some(id.clone());
                    let locator = IrcAnnounceLocator::TorrentId {
                        tracker: def.def.tracker_key.clone(),
                        torrent_id: id,
                        slug: meta.slug.clone(),
                    }
                    .to_uri();
                    let is_fl = def.def.safety_profile == TrackerSafetyProfile::BtnStrict
                        || has_freeleech_token(
                            &finished.lines.join(" | ").replacen(&title, " ", 1),
                            &def.def.freeleech_tokens,
                        );
                    out.push(ParsedAnnounce {
                        announce: IrcAnnounce {
                            tracker: finished.tracker_label,
                            title,
                            download_url: locator,
                            size_bytes: finished.size_bytes,
                            is_freeleech: is_fl,
                            metadata: Some(meta),
                        },
                        tracker_key: def.def.tracker_key.clone(),
                        raw_secret_url: None,
                    });
                    return out;
                }
            }
            if pending.lines.len() >= pending.max_lines {
                let joined = pending.lines.join(" | ");
                if let Some(parsed) = parse_with_compiled_definition(tracker_label, def, &joined) {
                    out.push(parsed);
                }
            } else {
                self.pending = Some(pending);
            }
            return out;
        }

        if let Some(parsed) = parse_with_compiled_definition(tracker_label, def, clean) {
            out.push(parsed);
        }
        out
    }

    fn feed_btn_block(&mut self, tracker_label: &str, clean: &str) -> Vec<ParsedAnnounce> {
        static LINE1_RE: OnceLock<Regex> = OnceLock::new();
        static LINE2_RE: OnceLock<Regex> = OnceLock::new();
        let line1_re = LINE1_RE
            .get_or_init(|| Regex::new(r"(?i)^NOW BROADCASTING!\s*\[\s*(.+?)\s*\]$").unwrap());
        let line2_re =
            LINE2_RE.get_or_init(|| Regex::new(r"(?i)^\[ Title: .* \] \[ Series: .* \]$").unwrap());

        let mut emitted = Vec::new();
        if let Some(caps) = line1_re.captures(clean) {
            if let Some(prev) = self.pending.take() {
                emitted.push(ParsedAnnounce {
                    announce: IrcAnnounce {
                        tracker: prev.tracker_label,
                        title: prev.title,
                        download_url: "irc://btn/announce".to_string(),
                        size_bytes: prev.size_bytes,
                        is_freeleech: true,
                        metadata: Some(prev.metadata),
                    },
                    tracker_key: "btn".to_string(),
                    raw_secret_url: None,
                });
            }
            if let Some(rel) = caps.get(1).map(|m| m.as_str().trim().to_string()) {
                if !rel.is_empty() {
                    let mut meta = AnnounceMetadata::default();
                    enrich_announce_metadata(&mut meta, &rel);
                    self.pending = Some(PendingBlock {
                        tracker_label: tracker_label.to_string(),
                        tracker_key: "btn".to_string(),
                        channel: String::new(),
                        sender: String::new(),
                        lines: vec![clean.to_string()],
                        title: rel,
                        size_bytes: 0,
                        metadata: meta,
                        started_at: Instant::now(),
                        max_lines: 4,
                        timeout: Duration::from_secs(5),
                    });
                }
            }
            return emitted;
        }

        if let Some(mut p) = self.pending.take() {
            p.lines.push(clean.to_string());
            if line2_re.is_match(clean) {
                enrich_announce_metadata(&mut p.metadata, clean);
                if p.lines.len() >= p.max_lines {
                    emitted.push(ParsedAnnounce {
                        announce: IrcAnnounce {
                            tracker: p.tracker_label,
                            title: p.title,
                            download_url: "irc://btn/announce".to_string(),
                            size_bytes: p.size_bytes,
                            is_freeleech: true,
                            metadata: Some(p.metadata),
                        },
                        tracker_key: "btn".to_string(),
                        raw_secret_url: None,
                    });
                } else {
                    self.pending = Some(p);
                }
                return emitted;
            }
            if !is_non_release_irc_message(clean)
                && (clean.contains("torrents.php")
                    || clean.contains("action=download")
                    || clean.contains("torrentid="))
            {
                enrich_announce_metadata(&mut p.metadata, clean);
                if let Some(id) = extract_torrent_id(clean) {
                    p.metadata.torrent_id = Some(id.clone());
                    emitted.push(ParsedAnnounce {
                        announce: IrcAnnounce {
                            tracker: p.tracker_label,
                            title: p.title,
                            download_url: format!("irc://btn/torrent/{id}"),
                            size_bytes: p.size_bytes,
                            is_freeleech: true,
                            metadata: Some(p.metadata),
                        },
                        tracker_key: "btn".to_string(),
                        raw_secret_url: None,
                    });
                    return emitted;
                }
            }
            enrich_announce_metadata(&mut p.metadata, clean);
            let sz = parse_size_to_bytes(clean);
            if sz > 0 {
                p.size_bytes = sz;
            }
            if p.lines.len() >= p.max_lines {
                emitted.push(ParsedAnnounce {
                    announce: IrcAnnounce {
                        tracker: p.tracker_label,
                        title: p.title,
                        download_url: "irc://btn/announce".to_string(),
                        size_bytes: p.size_bytes,
                        is_freeleech: true,
                        metadata: Some(p.metadata),
                    },
                    tracker_key: "btn".to_string(),
                    raw_secret_url: None,
                });
            } else {
                self.pending = Some(p);
            }
            return emitted;
        }

        if !is_non_release_irc_message(clean)
            && clean.contains(" | ")
            && clean.to_ascii_lowercase().contains("torrents.php")
        {
            if let Some(ann) = parse_btn_announce(tracker_label, clean) {
                emitted.push(ParsedAnnounce {
                    announce: ann,
                    tracker_key: "btn".to_string(),
                    raw_secret_url: None,
                });
            }
        }
        emitted
    }
}

/// Stateful multi-line accumulator preserving exact backwards compatibility for callers.
#[derive(Debug, Default)]
pub struct BtnMultiLineAssembler {
    inner: MultiLineAssembler,
}

impl BtnMultiLineAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn has_pending(&self) -> bool {
        self.inner.has_pending()
    }

    pub fn flush_stale(&mut self, max_age: Duration) -> Option<IrcAnnounce> {
        self.inner.flush_stale(max_age).map(|p| p.announce)
    }

    pub fn feed(&mut self, net: &IrcNetworkConfig, raw_body: &str) -> Vec<IrcAnnounce> {
        let def = net
            .tracker_preset
            .as_deref()
            .and_then(|p| shared_definitions().get(p))
            .or_else(|| shared_definitions().find_by_tracker_key(&net.name));
        self.inner
            .feed_with_definition(net, def, raw_body)
            .into_iter()
            .map(|p| p.announce)
            .collect()
    }
}

pub fn parse_btn_announce(tracker: &str, clean: &str) -> Option<IrcAnnounce> {
    if clean.trim().is_empty() || is_non_release_irc_message(clean) {
        return None;
    }
    let tid = extract_btn_torrent_id(clean)?;
    let download_url = format!("irc://btn/torrent/{tid}");
    let is_freeleech = true;
    let size_bytes = parse_size_to_bytes(clean);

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

    let mut metadata = AnnounceMetadata {
        torrent_id: Some(tid),
        ..Default::default()
    };
    enrich_announce_metadata(&mut metadata, clean);

    Some(IrcAnnounce {
        tracker: tracker.to_string(),
        title,
        download_url,
        size_bytes,
        is_freeleech,
        metadata: Some(metadata),
    })
}

pub fn parse_ptp_announce(tracker: &str, clean: &str) -> Option<IrcAnnounce> {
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
    let download_url = match (&tid, valid_url) {
        (Some(id), _) => format!("irc://ptp/torrent/{id}"),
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

    let mut metadata = AnnounceMetadata {
        torrent_id: tid,
        ..Default::default()
    };
    enrich_announce_metadata(&mut metadata, clean);

    Some(IrcAnnounce {
        tracker: tracker.to_string(),
        title,
        download_url,
        size_bytes,
        is_freeleech,
        metadata: Some(metadata),
    })
}

pub fn parse_with_compiled_definition(
    tracker_label: &str,
    def: &CompiledDefinition,
    clean: &str,
) -> Option<ParsedAnnounce> {
    if clean.trim().is_empty() || is_non_release_irc_message(clean) {
        return None;
    }
    let tracker_key = def.def.tracker_key.clone();
    if tracker_key == "btn" {
        return parse_btn_announce(tracker_label, clean).map(|a| ParsedAnnounce {
            announce: a,
            tracker_key,
            raw_secret_url: None,
        });
    }
    if tracker_key == "ptp" {
        return parse_ptp_announce(tracker_label, clean).map(|a| ParsedAnnounce {
            announce: a,
            tracker_key,
            raw_secret_url: None,
        });
    }

    for pat in &def.patterns {
        let Some(caps) = pat.regex.captures(clean) else {
            continue;
        };
        let Some(title) = caps
            .name("title")
            .map(|m| m.as_str().trim().to_string())
            .filter(|s| !s.is_empty())
        else {
            continue;
        };

        let mut meta = AnnounceMetadata::default();
        if let Some(cat) = caps.name("category").map(|m| m.as_str().trim().to_string()) {
            if !cat.is_empty() {
                meta.category = Some(cat);
            }
        }
        if let Some(up) = caps.name("uploader").map(|m| m.as_str().trim().to_string()) {
            if !up.is_empty() {
                meta.uploader = Some(up);
            }
        }
        if let Some(slug) = caps.name("slug").map(|m| m.as_str().trim().to_string()) {
            if !slug.is_empty() {
                meta.slug = Some(slug);
            }
        }
        if let Some(tags_raw) = caps.name("tags").map(|m| m.as_str()) {
            meta.tags = tags_raw
                .split([',', '/', '|'])
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }
        if let Some(ih) = caps
            .name("info_hash")
            .map(|m| m.as_str().trim().to_ascii_lowercase())
        {
            if !ih.is_empty() {
                meta.info_hash = Some(ih);
            }
        }
        let torrent_id = caps
            .name("torrent_id")
            .or_else(|| caps.name("torrent_id2"))
            .map(|m| m.as_str().trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                caps.name("download_url")
                    .and_then(|u| extract_torrent_id(u.as_str()))
            });
        meta.torrent_id = torrent_id.clone();

        let raw_url_opt = caps
            .name("download_url")
            .map(|m| {
                m.as_str()
                    .trim()
                    .trim_end_matches([',', ';', ')', ']'])
                    .to_string()
            })
            .filter(|u| !is_non_torrent_url(&u.to_ascii_lowercase()));

        let (download_url, raw_secret_url) = if let Some(tid) = torrent_id {
            let locator = IrcAnnounceLocator::TorrentId {
                tracker: tracker_key.clone(),
                torrent_id: tid,
                slug: meta.slug.clone(),
            }
            .to_uri();
            let secret = raw_url_opt
                .filter(|u| url_contains_sensitive_params(u))
                .map(SecretString::new);
            (locator, secret)
        } else if let Some(ref ih) = meta.info_hash {
            let locator = IrcAnnounceLocator::InfoHash {
                tracker: tracker_key.clone(),
                info_hash: ih.clone(),
            }
            .to_uri();
            (locator, raw_url_opt.map(SecretString::new))
        } else if let Some(u) = raw_url_opt {
            if url_contains_sensitive_params(&u) {
                (
                    format!("irc://{tracker_key}/pending"),
                    Some(SecretString::new(u)),
                )
            } else {
                (u, None)
            }
        } else {
            continue;
        };

        let size_bytes = caps
            .name("size")
            .map(|m| parse_size_to_bytes(m.as_str()))
            .filter(|sz| *sz > 0)
            .unwrap_or_else(|| parse_size_to_bytes(clean));

        let mut without_title = clean.to_string();
        if let Some(m) = caps.name("title") {
            without_title.replace_range(m.range(), " ");
        }
        let is_freeleech = pat.freeleech_default
            || caps
                .name("fl")
                .is_some_and(|m| !m.as_str().trim().is_empty())
            || has_freeleech_token(&without_title, &def.def.freeleech_tokens);
        if is_freeleech && meta.freeleech_percent.is_none() {
            meta.freeleech_percent = Some(100);
        }
        // Scene tags such as INTERNAL are part of the title, so it stays in here.
        let clean_low = clean.to_ascii_lowercase();
        if def
            .def
            .fasttorrent_tokens
            .iter()
            .any(|tok| contains_delimited_token(&clean_low, &tok.to_ascii_lowercase()))
        {
            meta.fasttorrent = true;
        }
        enrich_announce_metadata(&mut meta, clean);

        return Some(ParsedAnnounce {
            announce: IrcAnnounce {
                tracker: tracker_label.to_string(),
                title,
                download_url,
                size_bytes,
                is_freeleech,
                metadata: Some(meta),
            },
            tracker_key,
            raw_secret_url,
        });
    }

    parse_announce_body(tracker_label, clean, None).map(|a| {
        let raw_secret = if url_contains_sensitive_params(&a.download_url) {
            Some(SecretString::new(a.download_url.clone()))
        } else {
            None
        };
        ParsedAnnounce {
            announce: a,
            tracker_key,
            raw_secret_url: raw_secret,
        }
    })
}

pub fn parse_announce_for_network_with_def(
    net: &IrcNetworkConfig,
    def: Option<&CompiledDefinition>,
    raw_body: &str,
) -> Option<ParsedAnnounce> {
    let clean = strip_irc_formatting(raw_body);
    if is_non_release_irc_message(&clean) {
        return None;
    }
    if net.announce_regex.is_some() {
        let ann = parse_announce_body(&net.name, &clean, net.announce_regex.as_deref())?;
        let tracker_key = def
            .map(|d| d.def.tracker_key.clone())
            .unwrap_or_else(|| net.name.to_ascii_lowercase());
        let raw_secret = if url_contains_sensitive_params(&ann.download_url) {
            Some(SecretString::new(ann.download_url.clone()))
        } else {
            None
        };
        return Some(ParsedAnnounce {
            announce: ann,
            tracker_key,
            raw_secret_url: raw_secret,
        });
    }
    if let Some(d) = def {
        return parse_with_compiled_definition(&net.name, d, &clean);
    }
    let preset = net
        .tracker_preset
        .as_deref()
        .unwrap_or("generic")
        .trim()
        .to_ascii_lowercase();
    if let Some(d) = shared_definitions().get(&preset) {
        return parse_with_compiled_definition(&net.name, d, &clean);
    }
    parse_announce_body(&net.name, &clean, None).map(|a| ParsedAnnounce {
        raw_secret_url: if url_contains_sensitive_params(&a.download_url) {
            Some(SecretString::new(a.download_url.clone()))
        } else {
            None
        },
        tracker_key: net.name.to_ascii_lowercase(),
        announce: a,
    })
}

/// Dispatch announce parsing according to `IrcNetworkConfig::tracker_preset`
/// (`"btn"`, `"ptp"`, or `"generic"`). Strips mIRC color codes before parsing.
pub fn parse_announce_for_network(net: &IrcNetworkConfig, raw_body: &str) -> Option<IrcAnnounce> {
    let def = net
        .tracker_preset
        .as_deref()
        .and_then(|p| shared_definitions().get(p))
        .or_else(|| shared_definitions().find_by_tracker_key(&net.name));
    parse_announce_for_network_with_def(net, def, raw_body).map(|p| p.announce)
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
        let re = compile_bounded_regex(pat).ok()?;
        let caps = re.captures(&clean)?;
        let title = caps.name("title")?.as_str().trim().to_string();
        if title.is_empty() {
            return None;
        }
        let download_url = caps
            .name("url")
            .or_else(|| caps.name("download_url"))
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
    let download_url = match (valid_url, tid.as_ref()) {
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

    let mut metadata = AnnounceMetadata {
        torrent_id: tid,
        ..Default::default()
    };
    enrich_announce_metadata(&mut metadata, &clean);

    Some(IrcAnnounce {
        tracker: tracker.to_string(),
        title,
        download_url,
        size_bytes,
        is_freeleech,
        metadata: Some(metadata),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiline_assembler_emits_btn_block_without_unwraps() {
        let mut assembler = MultiLineAssembler::new();
        assert!(assembler
            .feed_btn_block("BTN", "NOW BROADCASTING! [Show.S01E01.1080p.WEB-DL-NTb]")
            .is_empty());
        assert!(assembler.has_pending());
        assert!(assembler
            .feed_btn_block("BTN", "[ Title: Pilot ] [ Series: Show ]")
            .is_empty());
        assert!(assembler.has_pending());
        let emitted = assembler.feed_btn_block(
            "BTN",
            "https://broadcasthe.net/torrents.php?action=download&id=987654",
        );
        assert_eq!(emitted.len(), 1);
        assert!(!assembler.has_pending());
        assert_eq!(emitted[0].announce.download_url, "irc://btn/torrent/987654");
    }

    #[test]
    fn auto018_btn_block_tracks_lines_and_flushes_at_max_lines_and_new_line1() {
        let mut assembler = MultiLineAssembler::new();
        assert!(assembler
            .feed_btn_block("BTN", "NOW BROADCASTING! [Show.A.S01E01.1080p.WEB-DL-NTb]")
            .is_empty());
        assert!(assembler
            .feed_btn_block("BTN", "[ Title: Pilot ] [ Series: Show A ]")
            .is_empty());
        assert!(assembler.feed_btn_block("BTN", "[ 1.2 GiB ]").is_empty());
        assert!(assembler.has_pending());
        assert_eq!(assembler.pending.as_ref().unwrap().lines.len(), 3);

        // New line 1 flushes the incomplete previous block cleanly.
        let flushed =
            assembler.feed_btn_block("BTN", "NOW BROADCASTING! [Show.B.S01E02.1080p.WEB-DL-NTb]");
        assert_eq!(flushed.len(), 1);
        assert!(flushed[0].announce.title.contains("Show.A"));
        assert!(assembler.has_pending());
        assert_eq!(assembler.pending.as_ref().unwrap().lines.len(), 1);

        // 4th non-URL line hits max_lines: 4 and flushes cleanly.
        assert!(assembler
            .feed_btn_block("BTN", "[ Title: Ep2 ] [ Series: Show B ]")
            .is_empty());
        assert!(assembler.feed_btn_block("BTN", "[ 1.4 GiB ]").is_empty());
        let capped = assembler.feed_btn_block("BTN", "[ extra line 4 ]");
        assert_eq!(capped.len(), 1);
        assert!(capped[0].announce.title.contains("Show.B"));
        assert!(!assembler.has_pending());
    }

    #[test]
    fn auto020_delimited_metadata_extraction_avoids_substring_false_positives() {
        let mut meta = AnnounceMetadata::default();
        enrich_announce_metadata(
            &mut meta,
            "Gravity.S01E01.1080p.WEB-DL.H.264-GRP | MKV / P2P",
        );
        assert_eq!(meta.container.as_deref(), Some("mkv"));
        assert_eq!(meta.origin.as_deref(), Some("P2P"));
        assert_eq!(meta.source.as_deref(), Some("web-dl"));
        assert!(!meta.foreign);

        let mut meta2 = AnnounceMetadata::default();
        enrich_announce_metadata(
            &mut meta2,
            "The.Foreigner.2017.Crime.Scene.1080p.BluRay.x264-GRP",
        );
        assert!(!meta2.foreign);
        assert_eq!(meta2.origin, None);
        assert_eq!(meta2.source.as_deref(), Some("bluray"));
        assert_eq!(meta2.container, None);

        let mut meta3 = AnnounceMetadata::default();
        enrich_announce_metadata(&mut meta3, "Charlottes.Web.2006");
        assert_eq!(meta3.source, None);

        let mut meta4 = AnnounceMetadata::default();
        enrich_announce_metadata(&mut meta4, "Show.S01E01.1080p.WEB.H.264-GRP");
        assert_eq!(meta4.source.as_deref(), Some("web"));
    }
}
