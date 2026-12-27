use ring::rand::{SecureRandom, SystemRandom};
use serde::{de::Error as _, Deserialize, Deserializer, Serialize, Serializer};
use std::cell::RefCell;
use std::fmt;
use zeroize::{Zeroize, ZeroizeOnDrop};

pub(crate) const SECRET_REF_PREFIX: &str = "__MONARR_SECRET_REF_";

struct SecretStash {
    nonce: String,
    secrets: Vec<SecretString>,
}

thread_local! {
    static SECRET_STASH: RefCell<Option<SecretStash>> = const { RefCell::new(None) };
}

/// Scoped thread-local stash allowing `MonarrConfig::apply_json_patch` to round-trip
/// redacted `SecretString` fields structurally without ever materializing plaintext into
/// unzeroized `serde_json::Value` trees.
pub(crate) struct SecretRoundtripScope {
    prev: Option<SecretStash>,
}

impl SecretRoundtripScope {
    pub(crate) fn enter() -> crate::Result<Self> {
        let mut nonce_bytes = [0u8; 16];
        SystemRandom::new().fill(&mut nonce_bytes).map_err(|_| {
            crate::MonarrError::Internal("CSPRNG failure creating secret roundtrip scope".into())
        })?;
        let nonce = hex::encode(nonce_bytes);
        let prev = SECRET_STASH.with(|cell| {
            cell.borrow_mut().replace(SecretStash {
                nonce,
                secrets: Vec::new(),
            })
        });
        Ok(Self { prev })
    }
}

impl Drop for SecretRoundtripScope {
    fn drop(&mut self) {
        let popped = SECRET_STASH.with(|cell| {
            let mut guard = cell.borrow_mut();
            std::mem::replace(&mut *guard, self.prev.take())
        });
        if let Some(mut stash) = popped {
            stash.nonce.zeroize();
            for secret in &mut stash.secrets {
                secret.zeroize();
            }
            stash.secrets.clear();
        }
    }
}

#[inline(never)]
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff = a.len() ^ b.len();
    for i in 0..max_len {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= usize::from(std::hint::black_box(x ^ y));
    }
    std::hint::black_box(diff) == 0
}

fn resolve_stashed_secret(rest: &str) -> Option<SecretString> {
    let body = rest.strip_suffix("__")?;
    let (nonce, idx_str) = body.split_once('_')?;
    let idx: usize = idx_str.parse().ok()?;
    SECRET_STASH.with(|cell| {
        let guard = cell.borrow();
        let stash = guard.as_ref()?;
        if constant_time_eq(stash.nonce.as_bytes(), nonce.as_bytes()) {
            stash.secrets.get(idx).cloned()
        } else {
            None
        }
    })
}

/// Wrapper for sensitive material (passkeys, API keys, passwords, cookies).
/// Zeroizes memory on drop and always redacts in `Debug`, `Display`, and default `Serialize`.
#[derive(Clone, Default, Zeroize, ZeroizeOnDrop)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose_secret(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<String> for SecretString {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for SecretString {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

impl PartialEq for SecretString {
    fn eq(&self, other: &Self) -> bool {
        constant_time_eq(self.0.as_bytes(), other.0.as_bytes())
    }
}

impl Eq for SecretString {}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret([REDACTED])")
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl Serialize for SecretString {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if self.0.is_empty() {
            return serializer.serialize_str("");
        }
        let token = SECRET_STASH.with(|cell| {
            let mut guard = cell.borrow_mut();
            guard.as_mut().map(|stash| {
                let idx = stash.secrets.len();
                stash.secrets.push(self.clone());
                format!("{SECRET_REF_PREFIX}{}_{idx}__", stash.nonce)
            })
        });
        match token {
            Some(tok) => serializer.serialize_str(&tok),
            None => serializer.serialize_str("[REDACTED]"),
        }
    }
}

impl<'de> Deserialize<'de> for SecretString {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        if let Some(rest) = raw.strip_prefix(SECRET_REF_PREFIX) {
            return resolve_stashed_secret(rest)
                .ok_or_else(|| D::Error::custom("invalid or expired secret reference"));
        }
        Ok(Self(raw))
    }
}

/// Redact passkeys, API keys, auth tokens, Telegram bot tokens, and userinfo from
/// tracker/indexer/proxy/streaming URLs (including `http://`, `https://`, `udp://`, `socks5://`,
/// `socks5h://`, `rtsp(s)://`, `rtmp(s)://`, `nntp(s)://`, `ws(s)://`, and percent-encoded
/// `magnet:?` tracker URLs) before emitting them in logs, error messages, or API/MCP responses.
/// For unparseable non-URL inputs this fails closed to `"[REDACTED_URL]"`; callers sanitizing
/// diagnostic prose should use [`redact_text_secrets`] or [`redact_embedded_urls`].
pub fn redact_url_secrets(raw_url: &str) -> String {
    redact_url_secrets_inner(raw_url, 0)
}

fn redact_url_secrets_inner(raw_url: &str, depth: u8) -> String {
    if depth > 2 {
        return "[REDACTED_URL]".to_string();
    }
    let (parse_input, had_redacted_userinfo) = match raw_url.find("://[REDACTED]@") {
        Some(idx)
            if idx > 0
                && raw_url[..idx]
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) =>
        {
            (
                format!(
                    "{}://monarr_redacted_userinfo@{}",
                    &raw_url[..idx],
                    &raw_url[idx + "://[REDACTED]@".len()..]
                ),
                true,
            )
        }
        _ => (raw_url.to_string(), false),
    };
    let Ok(mut parsed) = url::Url::parse(&parse_input) else {
        return "[REDACTED_URL]".to_string();
    };
    let is_magnet = parsed.scheme().eq_ignore_ascii_case("magnet");
    if !is_magnet && parsed.cannot_be_a_base() {
        return format!("{}:[REDACTED_URL]", parsed.scheme());
    }
    let is_socks = parsed.scheme().eq_ignore_ascii_case("socks5")
        || parsed.scheme().eq_ignore_ascii_case("socks5h");

    let uname = parsed.username();
    let redact_userinfo = had_redacted_userinfo
        || parsed.password().is_some()
        || (!uname.is_empty()
            && (is_socks
                || (uname.len() >= 12
                    && uname
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                    && (uname.len() >= 16
                        || uname.bytes().any(|b| b.is_ascii_digit())
                        || uname.contains('_')
                        || uname.contains('-')))));
    if redact_userinfo {
        let _ = parsed.set_password(None);
        let _ = parsed.set_username("monarr_redacted_userinfo");
    }

    // Redact sensitive query parameters.
    let sensitive_keys = [
        "apikey",
        "api_key",
        "apiuser",
        "api_user",
        "passkey",
        "authkey",
        "torrent_pass",
        "irckey",
        "irc_key",
        "rsskey",
        "rss_key",
        "cableguy",
        "token",
        "key",
        "secret",
        "client_secret",
        "password",
        "pid",
        "auth",
    ];
    let has_password_param = parsed
        .query_pairs()
        .any(|(k, _)| k.eq_ignore_ascii_case("password"));
    let pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .map(|(k, v)| {
            let kl = k.to_ascii_lowercase();
            if (has_password_param && kl == "username")
                || sensitive_keys.iter().any(|s| {
                    kl == *s
                        || kl.contains("passkey")
                        || kl.contains("token")
                        || kl.contains("irckey")
                        || kl.contains("authkey")
                        || kl.contains("torrent_pass")
                        || kl.contains("rsskey")
                        || kl.contains("rss_key")
                        || kl.contains("apikey")
                        || kl.contains("api_key")
                        || kl.contains("apiuser")
                        || kl.contains("api_user")
                        || kl.contains("client_secret")
                })
            {
                (k.into_owned(), "REDACTED".to_string())
            } else if is_magnet && matches!(kl.as_str(), "tr" | "ws" | "xs" | "as") {
                (k.into_owned(), redact_url_secrets_inner(&v, depth + 1))
            } else {
                (k.into_owned(), v.into_owned())
            }
        })
        .collect();
    if !pairs.is_empty() {
        let mut qp = parsed.query_pairs_mut();
        qp.clear();
        for (k, v) in pairs {
            qp.append_pair(&k, &v);
        }
    }

    // Redact long hex/alnum/token passkey path segments common in private tracker announce URLs,
    // plus Live TV / Xtream Codes / HDHomeRun credential-bearing paths:
    //   - `/(live|movie|series|timeshift)/<user>/<pass>/...` -> `REDACTED/REDACTED`
    //   - `/livetv/(m3u|epg|stream)/<token>[/...]` -> `REDACTED`
    //   - `/livetv/logo/<sig>/<logo_id>` -> `REDACTED`
    //   - `/hdhr/<token>/...` -> `REDACTED` (preserving unauthed LAN filenames)
    // Exempt secret-free internal `irc://` locators (`irc://staged/<announce_id>`,
    // `irc://<tracker>/torrent/<id>`, `irc://<tracker>/hash/<ih>`) so >=20-char IDs/hashes pass cleanly.
    if !parsed.scheme().eq_ignore_ascii_case("irc") {
        let mut redacted_segments: Vec<String> = parsed
            .path_segments()
            .map(|segs| segs.map(str::to_string).collect())
            .unwrap_or_default();

        // 1. Structured Live TV / Xtream / HDHR path redaction (before length heuristics).
        let mut idx = 0;
        while idx < redacted_segments.len() {
            let seg_lower = redacted_segments[idx].to_ascii_lowercase();
            if matches!(
                seg_lower.as_str(),
                "live" | "movie" | "series" | "timeshift"
            ) && idx + 2 < redacted_segments.len()
            {
                redacted_segments[idx + 1] = "REDACTED".to_string();
                redacted_segments[idx + 2] = "REDACTED".to_string();
                idx += 3;
                continue;
            }
            if seg_lower == "livetv" && idx + 2 < redacted_segments.len() {
                let kind_lower = redacted_segments[idx + 1].to_ascii_lowercase();
                if matches!(kind_lower.as_str(), "m3u" | "epg" | "stream" | "logo") {
                    let tok_seg = &redacted_segments[idx + 2];
                    redacted_segments[idx + 2] = if kind_lower == "epg" {
                        if tok_seg.ends_with(".xml.gz") {
                            "REDACTED.xml.gz".to_string()
                        } else if tok_seg.ends_with(".xml") {
                            "REDACTED.xml".to_string()
                        } else {
                            "REDACTED".to_string()
                        }
                    } else {
                        "REDACTED".to_string()
                    };
                    idx += 3;
                    continue;
                }
            }
            if seg_lower == "hdhr" && idx + 1 < redacted_segments.len() {
                let next_lower = redacted_segments[idx + 1].to_ascii_lowercase();
                let is_unauthed_hdhr_endpoint = matches!(
                    next_lower.as_str(),
                    "discover.json"
                        | "lineup.json"
                        | "lineup_status.json"
                        | "lineup.post"
                        | "device.xml"
                        | "auto"
                );
                if !is_unauthed_hdhr_endpoint && !redacted_segments[idx + 1].is_empty() {
                    redacted_segments[idx + 1] = "REDACTED".to_string();
                    idx += 2;
                    continue;
                }
            }
            idx += 1;
        }

        // 2. Generic >=20-char token path segment and Telegram `bot<id>:<token>` redaction.
        for seg in &mut redacted_segments {
            if is_telegram_bot_segment(seg) {
                *seg = "bot[REDACTED]".to_string();
                continue;
            }
            if seg != "REDACTED"
                && !seg.starts_with("REDACTED.")
                && seg.len() >= 20
                && seg
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                *seg = "REDACTED_KEY".to_string();
            }
        }

        if !parsed.path().is_empty() && !redacted_segments.is_empty() {
            parsed.set_path(&format!("/{}", redacted_segments.join("/")));
        }
    }

    let mut out = parsed.to_string();
    if redact_userinfo {
        let prefix = format!("{}://monarr_redacted_userinfo@", parsed.scheme());
        if let Some(rest) = out.strip_prefix(&prefix) {
            out = format!("{}://[REDACTED]@{rest}", parsed.scheme());
        }
    }
    redact_prefixed_capability_tokens(&out, "REDACTED")
}

const REDACTABLE_URL_SCHEMES: &[&str] = &[
    "http://",
    "https://",
    "udp://",
    "socks5://",
    "socks5h://",
    "rtsp://",
    "rtsps://",
    "rtmp://",
    "rtmps://",
    "nntp://",
    "nntps://",
    "ws://",
    "wss://",
];

const SLASHLESS_URL_PREFIXES: &[&str] = &[
    "socks5h:", "socks5:", "https:", "http:", "rtsps:", "rtsp:", "rtmps:", "rtmp:", "nntps:",
    "nntp:", "wss:", "ws:", "udp:",
];

fn starts_with_redactable_url_scheme(lower: &str) -> bool {
    REDACTABLE_URL_SCHEMES.iter().any(|s| lower.starts_with(s)) || lower.starts_with("magnet:?")
}

fn contains_redactable_url_scheme(lower: &str) -> bool {
    REDACTABLE_URL_SCHEMES.iter().any(|s| lower.contains(s)) || lower.contains("magnet:?")
}

fn is_telegram_bot_segment(seg: &str) -> bool {
    if seg.len() < 19 || !seg[..3].eq_ignore_ascii_case("bot") {
        return false;
    }
    let Some((digits, tok)) = seg[3..].split_once(':') else {
        return false;
    };
    digits.len() >= 5
        && digits.bytes().all(|b| b.is_ascii_digit())
        && tok.len() >= 10
        && tok
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn find_url_start(text: &str) -> Option<(usize, bool)> {
    let bytes = text.as_bytes();
    for i in 0..bytes.len() {
        let rem = &bytes[i..];
        if REDACTABLE_URL_SCHEMES
            .iter()
            .any(|s| rem.len() >= s.len() && rem[..s.len()].eq_ignore_ascii_case(s.as_bytes()))
        {
            return Some((i, false));
        }
        if rem.len() >= 8 && rem[..8].eq_ignore_ascii_case(b"magnet:?") {
            return Some((i, true));
        }
        if i == 0 || !bytes[i - 1].is_ascii_alphanumeric() {
            let prefix_len = SLASHLESS_URL_PREFIXES
                .iter()
                .find(|p| rem.len() >= p.len() && rem[..p.len()].eq_ignore_ascii_case(p.as_bytes()))
                .map(|p| p.len());
            if let Some(plen) = prefix_len {
                if let Some(&next) = rem.get(plen) {
                    if !next.is_ascii_whitespace()
                        && !matches!(next, b'\'' | b'"' | b')' | b']' | b'>' | b',')
                    {
                        let after = &text[i..];
                        let end = find_embedded_url_end(after, false);
                        let span = &after[..end];
                        let span_lower = span.to_ascii_lowercase();
                        if span.contains('@')
                            || span_lower.contains("passkey=")
                            || span_lower.contains("password=")
                            || span_lower.contains("token=")
                            || span_lower.contains("secret=")
                            || span_lower.contains("authkey=")
                            || span_lower.contains("apikey=")
                            || span_lower.contains("api_key=")
                        {
                            return Some((i, false));
                        }
                    }
                }
            }
        }
    }
    None
}

fn find_embedded_url_end(after: &str, is_magnet: bool) -> usize {
    let authority_start = after.find("://").map_or(0, |idx| idx + 3);
    let mut in_authority = !is_magnet && authority_start > 0;
    let mut authority_bracket_depth = 0usize;
    for (idx, ch) in after.char_indices() {
        if idx >= authority_start && in_authority {
            if matches!(ch, '/' | '?' | '#') {
                in_authority = false;
                authority_bracket_depth = 0;
            } else if ch == '[' {
                authority_bracket_depth += 1;
                continue;
            } else if ch == ']' && authority_bracket_depth > 0 {
                authority_bracket_depth -= 1;
                continue;
            }
        }
        if ch.is_whitespace()
            || matches!(ch, '\'' | '"' | ')' | ']' | '>')
            || (!is_magnet && ch == ',')
        {
            return idx;
        }
    }
    after.len()
}

/// Redact embedded URLs across all supported schemes (`http`, `https`, `udp`, `socks5(h)`,
/// `rtsp(s)`, `rtmp(s)`, `nntp(s)`, `ws(s)`, `magnet:?`) inside prose error messages or logs,
/// keeping HTTP status codes, hostnames, and diagnostic error text intact.
pub fn redact_embedded_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((start, is_magnet)) = find_url_start(rest) {
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        let end = find_embedded_url_end(after, is_magnet);
        let url_span = &after[..end];
        out.push_str(&redact_url_secrets(url_span));
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

fn is_secret_text_kv_key(key: &str) -> bool {
    let kl = key.to_ascii_lowercase();
    matches!(
        kl.as_str(),
        "api_key"
            | "apikey"
            | "api_user"
            | "apiuser"
            | "password"
            | "token"
            | "secret"
            | "client_secret"
            | "passkey"
            | "authkey"
            | "torrent_pass"
            | "irckey"
            | "irc_key"
            | "rsskey"
            | "rss_key"
            | "cableguy"
            | "session_key"
            | "auth"
    ) || kl.contains("api_key")
        || kl.contains("apikey")
        || kl.contains("passkey")
        || kl.contains("authkey")
        || kl.contains("torrent_pass")
        || kl.contains("rsskey")
        || kl.contains("rss_key")
        || kl.contains("irckey")
        || kl.contains("irc_key")
        || kl.contains("apiuser")
        || kl.contains("api_user")
        || kl.contains("client_secret")
        || kl.ends_with("_password")
        || kl.ends_with("_token")
        || kl.ends_with("_secret")
}

fn redact_telegram_bot_tokens(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    let mut copy_from = 0usize;
    while i + 3 < bytes.len() {
        let at_boundary = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        if at_boundary && bytes[i..i + 3].eq_ignore_ascii_case(b"bot") {
            let mut j = i + 3;
            let digits_start = j;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j - digits_start >= 5 && bytes.get(j) == Some(&b':') {
                let tok_start = j + 1;
                let mut k = tok_start;
                while k < bytes.len()
                    && (bytes[k].is_ascii_alphanumeric() || matches!(bytes[k], b'_' | b'-'))
                {
                    k += 1;
                }
                if k - tok_start >= 10 {
                    out.push_str(&text[copy_from..i]);
                    out.push_str("bot[REDACTED]");
                    i = k;
                    copy_from = k;
                    continue;
                }
            }
        }
        i += 1;
    }
    if copy_from == 0 {
        return text.to_string();
    }
    out.push_str(&text[copy_from..]);
    out
}

fn redact_http_auth_headers(text: &str) -> String {
    const HEADERS: &[&str] = &[
        "proxy-authorization:",
        "authorization:",
        "set-cookie:",
        "cookie:",
        "x-api-key:",
        "x-plex-token:",
        "x-emby-token:",
        "x-mediabrowser-token:",
    ];
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    let mut copy_from = 0usize;
    while i < bytes.len() {
        let at_boundary = i == 0 || (!bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'-');
        if at_boundary {
            let rem = &bytes[i..];
            if let Some(hdr) = HEADERS
                .iter()
                .find(|h| rem.len() >= h.len() && rem[..h.len()].eq_ignore_ascii_case(h.as_bytes()))
            {
                let header_end = i + hdr.len();
                let mut val_start = header_end;
                while val_start < bytes.len() && matches!(bytes[val_start], b' ' | b'\t') {
                    val_start += 1;
                }
                let mut val_end = val_start;
                while val_end < bytes.len()
                    && !matches!(bytes[val_end], b'\r' | b'\n' | b'"' | b'\'')
                {
                    val_end += 1;
                }
                let val_slice = &text[val_start..val_end];
                if !val_slice.trim().is_empty() && val_slice.trim() != "[REDACTED]" {
                    out.push_str(&text[copy_from..val_start]);
                    out.push_str("[REDACTED]");
                    i = val_end;
                    copy_from = val_end;
                    continue;
                }
            }
        }
        i += 1;
    }
    if copy_from == 0 {
        return text.to_string();
    }
    out.push_str(&text[copy_from..]);
    out
}

fn redact_raw_secret_kv_pairs(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    let mut copy_from = 0usize;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let at_boundary =
                i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            let key_start = i;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            if at_boundary && bytes.get(i) == Some(&b'=') {
                let key = &text[key_start..i];
                if is_secret_text_kv_key(key) {
                    let val_start = i + 1;
                    let mut val_end = val_start;
                    while val_end < bytes.len() {
                        let b = bytes[val_end];
                        if b.is_ascii_whitespace()
                            || matches!(b, b'&' | b';' | b',' | b'\'' | b'"' | b')' | b']' | b'>')
                        {
                            break;
                        }
                        val_end += 1;
                    }
                    let val = &text[val_start..val_end];
                    if !val.is_empty() && val != "REDACTED" && val != "[REDACTED]" {
                        out.push_str(&text[copy_from..val_start]);
                        out.push_str("REDACTED");
                        copy_from = val_end;
                    }
                    i = val_end;
                    continue;
                }
            }
        } else {
            i += 1;
        }
    }
    if copy_from == 0 {
        return text.to_string();
    }
    out.push_str(&text[copy_from..]);
    out
}

fn redact_prefixed_capability_tokens(text: &str, replacement: &str) -> String {
    const PREFIXES: &[&str] = &["scap1.", "svch1.", "cap1."];
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    let mut copy_from = 0usize;
    while i < bytes.len() {
        let at_boundary = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if at_boundary {
            let rem = &bytes[i..];
            if let Some(prefix) = PREFIXES
                .iter()
                .find(|p| rem.len() > p.len() && rem[..p.len()].eq_ignore_ascii_case(p.as_bytes()))
            {
                let tok_start = i + prefix.len();
                let mut tok_end = tok_start;
                while tok_end < bytes.len()
                    && (bytes[tok_end].is_ascii_alphanumeric()
                        || matches!(bytes[tok_end], b'_' | b'-'))
                {
                    tok_end += 1;
                }
                if tok_end > tok_start {
                    let body = &text[tok_start..tok_end];
                    if body != "REDACTED" {
                        out.push_str(&text[copy_from..tok_start]);
                        out.push_str(replacement);
                        copy_from = tok_end;
                    }
                    i = tok_end;
                    continue;
                }
            }
        }
        i += 1;
    }
    if copy_from == 0 {
        return text.to_string();
    }
    out.push_str(&text[copy_from..]);
    out
}

fn has_redactable_text_secret(lower: &str) -> bool {
    contains_redactable_url_scheme(lower)
        || lower.contains("scap1.")
        || lower.contains("svch1.")
        || lower.contains("cap1.")
        || lower.contains("bot")
        || lower.contains("authorization:")
        || lower.contains("cookie:")
        || lower.contains("x-api-key:")
        || lower.contains("x-plex-token:")
        || lower.contains("x-emby-token:")
        || lower.contains("x-mediabrowser-token:")
        || lower.contains("api_key=")
        || lower.contains("apikey=")
        || lower.contains("api_user=")
        || lower.contains("apiuser=")
        || lower.contains("password=")
        || lower.contains("token=")
        || lower.contains("secret=")
        || lower.contains("passkey=")
        || lower.contains("authkey=")
        || lower.contains("torrent_pass=")
        || lower.contains("rsskey=")
        || lower.contains("rss_key=")
        || lower.contains("irckey=")
        || lower.contains("irc_key=")
}

/// Redact embedded URLs (all supported schemes), HTTP auth headers (`Authorization`,
/// `Proxy-Authorization`, `Cookie`, `Set-Cookie`, `X-Api-Key`, `X-Plex-Token`,
/// `X-Emby-Token`, `X-MediaBrowser-Token`), prefixed capability/lease/voucher tokens
/// (`cap1.`, `scap1.`, `svch1.`), Telegram `bot<id>:<token>` tokens, and raw `key=value`
/// secrets (`api_key=`, `password=`, `token=`, `secret=`, `passkey=`, etc.) inside
/// arbitrary prose strings while preserving surrounding diagnostics.
pub fn redact_text_secrets(text: &str) -> String {
    let urls = redact_embedded_urls(text);
    let headers = redact_http_auth_headers(&urls);
    let bots = redact_telegram_bot_tokens(&headers);
    let kvs = redact_raw_secret_kv_pairs(&bots);
    redact_prefixed_capability_tokens(&kvs, "[REDACTED]")
}

fn is_dial_spec_object(map: &serde_json::Map<String, serde_json::Value>) -> bool {
    let Some(key_str) = map.get("key").and_then(|v| v.as_str()) else {
        return false;
    };
    !key_str.is_empty()
        && key_str.len() <= 64
        && key_str.contains('_')
        && key_str
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && map.get("subsystem").and_then(|v| v.as_str()).is_some()
        && map.get("unit").and_then(|v| v.as_str()).is_some()
        && map.get("hard_min").and_then(|v| v.as_u64()).is_some()
        && map.get("hard_max").and_then(|v| v.as_u64()).is_some()
}

fn redact_proxy_url_value(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(parsed) = url::Url::parse(trimmed) {
        if !parsed.username().is_empty() || parsed.password().is_some() {
            let mut scrubbed = redact_url_secrets(trimmed);
            if let Ok(recheck) = url::Url::parse(&scrubbed) {
                if !recheck.username().is_empty() || recheck.password().is_some() {
                    let mut p = recheck;
                    let _ = p.set_password(None);
                    let _ = p.set_username("monarr_redacted_userinfo");
                    let mut out = p.to_string();
                    let prefix = format!("{}://monarr_redacted_userinfo@", p.scheme());
                    if let Some(rest) = out.strip_prefix(&prefix) {
                        out = format!("{}://[REDACTED]@{rest}", p.scheme());
                    }
                    scrubbed = out;
                }
            }
            return scrubbed;
        }
        return redact_url_secrets(trimmed);
    }
    if trimmed.contains("://") {
        return redact_embedded_urls(trimmed);
    }
    "[REDACTED]".to_string()
}

/// Recursively redact secret fields (`passkey`, `authkey`, `torrent_pass`, `api_key`, `irc_key`,
/// `session_key`, `password`, `token`, `secret`), credentialed URLs (including `proxy_url`),
/// and email addresses inside arbitrary JSON payloads while preserving non-secret `DialSpec.key`
/// identifiers.
pub fn redact_json_secrets(val: &mut serde_json::Value) {
    const SECRET_KEYS: &[&str] = &[
        "key",
        "session_key",
        "passkey",
        "torrent_pass",
        "authkey",
        "api_key",
        "apikey",
        "apiuser",
        "api_user",
        "irc_key",
        "irckey",
        "rss_key",
        "rsskey",
        "cableguy",
        "password",
        "secret",
        "client_secret",
        "token",
        "nickserv_password",
        "invite_command",
    ];
    match val {
        serde_json::Value::Object(map) => {
            let dial_spec = is_dial_spec_object(map);
            for (k, v) in map.iter_mut() {
                let kl = k.to_ascii_lowercase();
                if kl == "proxy_url" || kl.ends_with("_proxy_url") {
                    if let serde_json::Value::String(s) = v {
                        if !s.is_empty() {
                            *s = redact_proxy_url_value(s);
                        }
                        continue;
                    }
                }
                let is_exempt_dial_key = dial_spec && kl == "key";
                let is_secret_key = !is_exempt_dial_key
                    && (SECRET_KEYS.iter().any(|sk| kl == *sk)
                        || matches!(
                            kl.as_str(),
                            "authorization"
                                | "proxy-authorization"
                                | "cookie"
                                | "set-cookie"
                                | "x-api-key"
                                | "x-plex-token"
                                | "x-emby-token"
                                | "x-mediabrowser-token"
                        )
                        || kl.contains("api_key")
                        || kl.contains("apikey")
                        || kl.contains("passkey")
                        || kl.contains("authkey")
                        || kl.contains("torrent_pass")
                        || kl.contains("irckey")
                        || kl.contains("irc_key")
                        || kl.contains("rsskey")
                        || kl.contains("rss_key")
                        || kl.contains("apiuser")
                        || kl.contains("api_user")
                        || kl.contains("client_secret")
                        || kl.ends_with("_secret")
                        || kl.ends_with("_password")
                        || kl.ends_with("_token"));
                if is_secret_key {
                    if let serde_json::Value::String(s) = v {
                        if !s.is_empty() {
                            *s = "[REDACTED]".to_string();
                        }
                        continue;
                    }
                }
                if kl == "email" {
                    if let serde_json::Value::String(s) = v {
                        if s.contains('@') {
                            *s = "[REDACTED_EMAIL]".to_string();
                            continue;
                        }
                    }
                }
                redact_json_secrets(v);
            }
        }
        serde_json::Value::Array(arr) => {
            for item in arr.iter_mut() {
                redact_json_secrets(item);
            }
        }
        serde_json::Value::String(s) => {
            let lower = s.to_ascii_lowercase();
            if starts_with_redactable_url_scheme(&lower) && !s.chars().any(char::is_whitespace) {
                let redacted = redact_url_secrets(s);
                // Preserve origin-only URLs (e.g. `http://127.0.0.1:9091`) verbatim when
                // redaction made no security change other than WHATWG's canonical trailing `/`.
                if redacted != *s && redacted.strip_suffix('/') != Some(s.as_str()) {
                    *s = redacted;
                }
            } else if has_redactable_text_secret(&lower) {
                *s = redact_text_secrets(s);
            }
        }
        _ => {}
    }
}

/// Redact secrets inside audit details or error strings: scrubs embedded URLs
/// (`http`, `https`, `udp`, `magnet`, `socks5`, `socks5h`) and, when the text is JSON
/// or contains a `prefix:{...}` JSON suffix (e.g. `config_patch:{...}` or
/// `transfer_tune:<hash>:{...}`), parses the JSON, runs `redact_json_secrets`, and
/// re-serializes so stringified `auth_token`, `password`, `proxy_url`, and URL secrets
/// are scrubbed.
pub fn redact_audit_detail(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while !rest.is_empty() {
        let mut found = None;
        for (idx, ch) in rest.char_indices() {
            if ch != '{' && ch != '[' {
                continue;
            }
            let prefix_trimmed = rest[..idx].trim_end();
            let valid_boundary = idx == 0
                || prefix_trimmed.ends_with(':')
                || prefix_trimmed.ends_with('=')
                || (ch == '{'
                    && (prefix_trimmed.ends_with('(')
                        || rest[..idx].ends_with(char::is_whitespace)));
            if !valid_boundary {
                continue;
            }
            let mut stream =
                serde_json::Deserializer::from_str(&rest[idx..]).into_iter::<serde_json::Value>();
            if let Some(Ok(mut val)) = stream.next() {
                if matches!(
                    val,
                    serde_json::Value::Object(_) | serde_json::Value::Array(_)
                ) {
                    let consumed = stream.byte_offset();
                    if consumed > 0 {
                        redact_json_secrets(&mut val);
                        let serialized =
                            serde_json::to_string(&val).unwrap_or_else(|_| "{}".to_string());
                        found = Some((idx, consumed, serialized));
                        break;
                    }
                }
            }
        }
        match found {
            Some((idx, consumed, serialized)) => {
                out.push_str(&redact_text_secrets(&rest[..idx]));
                out.push_str(&serialized);
                rest = &rest[idx + consumed..];
            }
            None => {
                out.push_str(&redact_text_secrets(rest));
                break;
            }
        }
    }
    out
}

/// Recursively redact both JSON secret fields/URLs and stringified JSON/URL details
/// (such as `config_patch:{...}` or slashless `socks5h:user:pw@host`) embedded inside
/// string values of a JSON `Value`.
pub fn redact_json_value_deep(val: &mut serde_json::Value) {
    redact_json_secrets(val);
    redact_json_value_strings(val);
}

fn redact_json_value_strings(val: &mut serde_json::Value) {
    match val {
        serde_json::Value::String(s) => {
            *s = redact_audit_detail(s);
        }
        serde_json::Value::Array(arr) => {
            for item in arr {
                redact_json_value_strings(item);
            }
        }
        serde_json::Value::Object(map) => {
            for v in map.values_mut() {
                redact_json_value_strings(v);
            }
        }
        _ => {}
    }
}

/// Returns `true` if `ch` is a bidi override/isolate, Unicode Tag (`U+E0000..=U+E007F`),
/// variation selector supplement, or zero-width invisible spoofing character.
pub fn is_dangerous_invisible_or_bidi(ch: char) -> bool {
    ('\u{202A}'..='\u{202E}').contains(&ch)
        || ('\u{2066}'..='\u{2069}').contains(&ch)
        || ('\u{E0000}'..='\u{E007F}').contains(&ch)
        || ('\u{E0100}'..='\u{E01EF}').contains(&ch)
        || matches!(
            ch,
            '\u{061C}'
                | '\u{200B}'
                | '\u{200C}'
                | '\u{200D}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{FEFF}'
        )
}

/// Strip dangerous control (other than `\n`/`\t`), bidi, zero-width, and Unicode Tag
/// characters from untrusted text while preserving arbitrary length (for audit/card text).
pub fn strip_dangerous_invisible_and_control(text: &str) -> String {
    text.chars()
        .filter(|&ch| {
            !((ch.is_control() && ch != '\n' && ch != '\t') || is_dangerous_invisible_or_bidi(ch))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_string_redacts_in_all_outputs() {
        let secret = SecretString::new("super_secret_passkey_123456");
        assert!(!format!("{secret:?}").contains("super_secret"));
        assert!(!format!("{secret}").contains("super_secret"));
        let json = serde_json::to_string(&secret).unwrap();
        assert_eq!(json, "\"[REDACTED]\"");
        assert_eq!(secret.expose_secret(), "super_secret_passkey_123456");
    }

    #[test]
    fn url_redaction_strips_passkey_path_and_query() {
        let raw = "https://tracker.example.org/0123456789abcdef0123456789abcdef/announce?apikey=mysecret&passkey=abc123&irckey=irc999&t=search";
        let clean = redact_url_secrets(raw);
        assert!(!clean.contains("0123456789abcdef"));
        assert!(!clean.contains("mysecret"));
        assert!(!clean.contains("abc123"));
        assert!(!clean.contains("irc999"));
        assert!(clean.contains("REDACTED_KEY"));
        assert!(clean.contains("t=search"));
    }

    #[test]
    fn json_redaction_scrubs_urls_keys_and_emails() {
        let mut payload = serde_json::json!({
            "params": { "key": "secret_api_key_value" },
            "DownloadURL": "https://broadcasthe.net/torrents.php?action=download&id=1&authkey=aaa&torrent_pass=bbb",
            "trackers": [{"url": "https://landof.tv/0123456789abcdef0123456789abcdef/announce"}],
            "Email": "user@example.com",
            "title": "Show.S01E01.1080p.WEB-DL"
        });
        redact_json_secrets(&mut payload);
        let serialized = payload.to_string();
        assert!(!serialized.contains("secret_api_key_value"));
        assert!(!serialized.contains("authkey=aaa"));
        assert!(!serialized.contains("torrent_pass=bbb"));
        assert!(!serialized.contains("0123456789abcdef"));
        assert!(!serialized.contains("user@example.com"));
        assert!(serialized.contains("Show.S01E01.1080p.WEB-DL"));
    }

    #[test]
    fn url_and_json_redaction_covers_userinfo_rsskey_apiuser_client_secret_and_20char_tokens() {
        let u1 = redact_url_secrets(
            "https://user:s3cr3t@tracker.example.org/announce/abc123_def456-ghi78901?rsskey=r1&apiuser=u1&client_secret=cs1&q=ok",
        );
        assert!(!u1.contains("user:s3cr3t"));
        assert!(!u1.contains("s3cr3t"));
        assert!(!u1.contains("abc123_def456-ghi78901"));
        assert!(!u1.contains("r1"));
        assert!(!u1.contains("u1"));
        assert!(!u1.contains("cs1"));
        assert!(u1.contains("REDACTED_KEY"));
        assert!(u1.contains("q=ok"));

        let u2 = redact_url_secrets("https://token_abc123456789@indexer.example/api");
        assert!(!u2.contains("token_abc123456789"));

        let mut j = serde_json::json!({
            "rss_key": "rss_secret",
            "apiuser": "apiuser_val_secret",
            "client_secret": "oauth_cs",
            "url": "https://ex.org/rss?rss_key=rk123&api_user=au123"
        });
        redact_json_secrets(&mut j);
        let s = j.to_string();
        assert!(!s.contains("rss_secret"));
        assert!(!s.contains("apiuser_val_secret"));
        assert!(!s.contains("oauth_cs"));
        assert!(!s.contains("rk123"));
        assert!(!s.contains("au123"));
    }

    #[test]
    fn json_redaction_scrubs_embedded_urls_in_prose_strings() {
        let mut j = serde_json::json!({
            "summary": "announce failed for https://tracker.example/0123456789abcdef0123456789abcdef/announce (HTTP 502)",
            "nested": {
                "msg": "GET https://api.example/rss?apikey=SECRET999 returned 403"
            }
        });
        redact_json_secrets(&mut j);
        let summary = j["summary"].as_str().unwrap();
        assert!(!summary.contains("0123456789abcdef"));
        assert!(summary.contains("REDACTED_KEY"));
        assert!(summary.contains("announce failed for "));
        assert!(summary.contains("(HTTP 502)"));
        let msg = j["nested"]["msg"].as_str().unwrap();
        assert!(!msg.contains("SECRET999"));
        assert!(msg.contains("returned 403"));
    }

    #[test]
    fn irc_locators_pass_through_without_mangling_long_segments() {
        let staged = "irc://staged/ann_0123456789abcdef0123456789";
        assert_eq!(redact_url_secrets(staged), staged);

        let torrent = "irc://btn/torrent/12345678901234567890";
        assert_eq!(redact_url_secrets(torrent), torrent);

        let hash = "irc://ptp/hash/0123456789abcdef0123456789abcdef01234567";
        assert_eq!(redact_url_secrets(hash), hash);

        let slug = "irc://bhd/torrent/12345678901234567890?slug=My.Release.2026";
        assert_eq!(redact_url_secrets(slug), slug);

        // Secret-bearing malformed irc URLs still get userinfo/query redacted.
        let leaky = redact_url_secrets("irc://user:s3cr3t@btn/torrent/123?passkey=pk999");
        assert!(!leaky.contains("s3cr3t"));
        assert!(!leaky.contains("pk999"));
        assert!(leaky.contains("passkey=REDACTED"));
    }

    #[test]
    fn url_redaction_scrubs_xtream_livetv_and_hdhr_credentials() {
        let xc_live = redact_url_secrets("https://iptv.example/live/alice/s3cr3tpass/12345.ts");
        assert_eq!(
            xc_live,
            "https://iptv.example/live/REDACTED/REDACTED/12345.ts"
        );

        let xc_prefixed =
            redact_url_secrets("https://monarr.local/xc/series/bob/my_pw_99/9876.mkv");
        assert_eq!(
            xc_prefixed,
            "https://monarr.local/xc/series/REDACTED/REDACTED/9876.mkv"
        );

        let xc_timeshift = redact_url_secrets(
            "https://iptv.example/timeshift/carol/pw123/60/2026-12-05:10-00/42.ts",
        );
        assert!(!xc_timeshift.contains("carol"));
        assert!(!xc_timeshift.contains("pw123"));
        assert!(xc_timeshift.contains("/timeshift/REDACTED/REDACTED/60/"));

        let xc_query = redact_url_secrets(
            "https://iptv.example/player_api.php?username=alice&password=secret_pw&action=get_live_streams",
        );
        assert!(!xc_query.contains("alice"));
        assert!(!xc_query.contains("secret_pw"));
        assert!(xc_query.contains("username=REDACTED"));
        assert!(xc_query.contains("password=REDACTED"));
        assert!(xc_query.contains("action=get_live_streams"));

        // Non-password username query param stays intact when password is not present.
        let non_pw_query = redact_url_secrets("https://api.example/users?username=publicuser");
        assert!(non_pw_query.contains("username=publicuser"));

        let m3u = redact_url_secrets("http://192.168.1.5:8787/livetv/m3u/ltv_abc1234567890");
        assert_eq!(m3u, "http://192.168.1.5:8787/livetv/m3u/REDACTED");

        let epg = redact_url_secrets("http://192.168.1.5:8787/livetv/epg/ltv_abc123.xml.gz");
        assert_eq!(epg, "http://192.168.1.5:8787/livetv/epg/REDACTED.xml.gz");

        let stream =
            redact_url_secrets("http://192.168.1.5:8787/livetv/stream/ltv_secret_tok/ch-101");
        assert_eq!(
            stream,
            "http://192.168.1.5:8787/livetv/stream/REDACTED/ch-101"
        );

        let hdhr = redact_url_secrets("http://192.168.1.5:8787/hdhr/ltv_tok999/auto/v101");
        assert_eq!(hdhr, "http://192.168.1.5:8787/hdhr/REDACTED/auto/v101");

        // Unauthed LAN HDHR endpoints are not mangled.
        let hdhr_lan = redact_url_secrets("http://192.168.1.5:8787/hdhr/discover.json");
        assert_eq!(hdhr_lan, "http://192.168.1.5:8787/hdhr/discover.json");
    }

    #[test]
    fn dial_spec_key_preserved_while_secret_keys_and_session_key_redacted() {
        let mut payload = serde_json::json!({
            "specs": [
                {
                    "key": "connection_speed_per_sec",
                    "subsystem": "discovery",
                    "unit": "dials/s",
                    "default": 0,
                    "hard_min": 0,
                    "hard_max": 200,
                    "regime": "all",
                    "tier": "config_leashed",
                    "paired_sensors": ["half_open_count"],
                    "description": "Max outbound dial rate"
                },
                {
                    "key": "max_unchoked_peers",
                    "subsystem": "choker",
                    "unit": "peers",
                    "default": 8,
                    "hard_min": 1,
                    "hard_max": 64,
                    "regime": "all",
                    "tier": "rl_tunable",
                    "paired_sensors": ["upload_rate_bps"],
                    "description": "Max unchoked upload slots"
                }
            ],
            "torrents": [
                {
                    "info_hash": "0123456789abcdef0123456789abcdef01234567",
                    "session_key": "deadbeef12345678",
                    "recent_announces": [
                        { "key": "announce_key_secret_99" }
                    ]
                }
            ],
            "credentials": {
                "key": "raw_secret_key_value"
            }
        });
        redact_json_secrets(&mut payload);
        assert_eq!(payload["specs"][0]["key"], "connection_speed_per_sec");
        assert_eq!(payload["specs"][1]["key"], "max_unchoked_peers");
        assert_eq!(payload["torrents"][0]["session_key"], "[REDACTED]");
        assert_eq!(
            payload["torrents"][0]["recent_announces"][0]["key"],
            "[REDACTED]"
        );
        assert_eq!(payload["credentials"]["key"], "[REDACTED]");
        let serialized = payload.to_string();
        assert!(!serialized.contains("deadbeef12345678"));
        assert!(!serialized.contains("announce_key_secret_99"));
        assert!(!serialized.contains("raw_secret_key_value"));
    }

    #[test]
    fn udp_and_magnet_tracker_urls_redact_passkeys() {
        let udp_path = redact_url_secrets(
            "udp://tracker.private.example:6969/0123456789abcdef0123456789abcdef/announce",
        );
        assert!(!udp_path.contains("0123456789abcdef"));
        assert!(udp_path.contains("REDACTED_KEY"));
        assert!(udp_path.starts_with("udp://tracker.private.example:6969/"));

        let udp_query = redact_url_secrets(
            "udp://tracker.private.example:6969/announce?passkey=udpsecret999&event=started",
        );
        assert!(!udp_query.contains("udpsecret999"));
        assert!(udp_query.contains("passkey=REDACTED"));
        assert!(udp_query.contains("event=started"));

        let magnet = "magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&dn=Release.2026&tr=https%3A%2F%2Flandof.tv%2F0123456789abcdef0123456789abcdef%2Fannounce&tr=udp%3A%2F%2Ftracker.priv%3A6969%2Ffedcba9876543210fedcba9876543210%2Fannounce%3Fpasskey%3Dmagsecret77";
        let clean_magnet = redact_url_secrets(magnet);
        assert!(!clean_magnet.contains("0123456789abcdef"));
        assert!(!clean_magnet.contains("fedcba9876543210"));
        assert!(!clean_magnet.contains("magsecret77"));
        assert!(clean_magnet.contains("REDACTED_KEY"));
        assert!(clean_magnet.contains("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));

        let prose = format!(
            "UDP failed for udp://tracker.private.example:6969/0123456789abcdef0123456789abcdef/announce and magnet {magnet} (timeout)"
        );
        let clean_prose = redact_embedded_urls(&prose);
        assert!(!clean_prose.contains("0123456789abcdef"));
        assert!(!clean_prose.contains("fedcba9876543210"));
        assert!(!clean_prose.contains("magsecret77"));
        assert!(clean_prose.contains("(timeout)"));

        let mut payload = serde_json::json!({
            "udp_tracker": "udp://tracker.private.example:6969/0123456789abcdef0123456789abcdef/announce",
            "magnet_uri": magnet,
            "error": prose
        });
        redact_json_secrets(&mut payload);
        let serialized = payload.to_string();
        assert!(!serialized.contains("0123456789abcdef"));
        assert!(!serialized.contains("fedcba9876543210"));
        assert!(!serialized.contains("magsecret77"));
    }

    #[test]
    fn socks5_urls_and_audit_details_redact_credentials_cleanly() {
        let s5 = redact_url_secrets("socks5://alice:s3cr3t_pw@proxy.internal:1080");
        assert_eq!(s5, "socks5://[REDACTED]@proxy.internal:1080");
        assert!(!s5.contains("%5B"));

        let s5h = redact_url_secrets("socks5h://bob:top_secret@127.0.0.1:1080");
        assert_eq!(s5h, "socks5h://[REDACTED]@127.0.0.1:1080");

        let s5h_user_only = redact_url_secrets("socks5h://bob@127.0.0.1:1080");
        assert_eq!(s5h_user_only, "socks5h://[REDACTED]@127.0.0.1:1080");

        let s5h_plain = redact_url_secrets("socks5h://127.0.0.1:1080");
        assert_eq!(s5h_plain, "socks5h://127.0.0.1:1080");

        let embedded = redact_embedded_urls(
            "dial failed via socks5h://alice:s3cr3t_pw@proxy.internal:1080 and socks5://u:p@10.0.0.5:1080 (timeout)",
        );
        assert!(!embedded.contains("alice"));
        assert!(!embedded.contains("s3cr3t_pw"));
        assert!(!embedded.contains("u:p"));
        assert!(embedded.contains("socks5h://[REDACTED]@proxy.internal:1080"));
        assert!(embedded.contains("socks5://[REDACTED]@10.0.0.5:1080"));

        let mut json_payload = serde_json::json!({
            "proxy_url": "socks5h://alice:s3cr3t_pw@proxy.internal:1080",
            "safe_proxy": "socks5h://127.0.0.1:1080",
            "note": "using socks5://user:pw@10.0.0.2:1080"
        });
        redact_json_secrets(&mut json_payload);
        assert_eq!(
            json_payload["proxy_url"],
            "socks5h://[REDACTED]@proxy.internal:1080"
        );
        assert_eq!(json_payload["safe_proxy"], "socks5h://127.0.0.1:1080");
        assert_eq!(
            json_payload["note"],
            "using socks5://[REDACTED]@10.0.0.2:1080"
        );

        let patch_detail = redact_audit_detail(
            r#"config_patch:{"web":{"auth_token":"web_secret_tok"},"bt":{"proxy_url":"socks5h://alice:s3cr3t_pw@proxy.internal:1080"}}"#,
        );
        assert!(!patch_detail.contains("web_secret_tok"));
        assert!(!patch_detail.contains("s3cr3t_pw"));
        assert!(patch_detail.starts_with("config_patch:"));
        assert!(patch_detail.contains("[REDACTED]"));
        assert!(patch_detail.contains("socks5h://[REDACTED]@proxy.internal:1080"));

        let tune_detail = redact_audit_detail(
            r#"transfer_tune:deadbeef:{"password":"pw_secret","trackers":{"add":["https://t.org/0123456789abcdef0123456789abcdef/announce?passkey=pk99"]}}"#,
        );
        assert!(tune_detail.starts_with("transfer_tune:deadbeef:"));
        assert!(!tune_detail.contains("pw_secret"));
        assert!(!tune_detail.contains("pk99"));
        assert!(!tune_detail.contains("0123456789abcdef"));

        let pure_json = redact_audit_detail(
            r#"{"auth_token":"secret_tok","proxy_url":"socks5://u:p@127.0.0.1:1080"}"#,
        );
        assert!(!pure_json.contains("secret_tok"));
        assert!(!pure_json.contains("u:p"));
        assert!(pure_json.contains("socks5://[REDACTED]@127.0.0.1:1080"));
        assert_eq!(redact_audit_detail(&pure_json), pure_json);
        assert_eq!(redact_url_secrets(&s5h), s5h);
        assert_eq!(
            redact_embedded_urls(&format!("via \"{s5h}\"")),
            "via \"socks5h://[REDACTED]@127.0.0.1:1080\""
        );
        assert_eq!(
            redact_embedded_urls("[http://alice:pw@[::1]:8080/api?passkey=pk1]"),
            "[http://[REDACTED]@[::1]:8080/api?passkey=REDACTED]"
        );

        let slashless = "socks5h:alice:pw99@127.0.0.1:1080";
        let slashless_url = redact_url_secrets(slashless);
        assert!(!slashless_url.contains("alice") && !slashless_url.contains("pw99"));
        assert_eq!(slashless_url, "socks5h:[REDACTED_URL]");
        assert_eq!(redact_url_secrets(&slashless_url), slashless_url);

        let slashless_prose = redact_audit_detail(
            "invalid proxy_url 'socks5h:alice:pw99@127.0.0.1:1080': expected scheme://host[:port]",
        );
        assert!(!slashless_prose.contains("alice") && !slashless_prose.contains("pw99"));
        assert!(slashless_prose.contains("socks5h:[REDACTED_URL]"));

        let paren_json = redact_audit_detail(r#"Approval ({"password":"pw_hidden","ok":true})"#);
        assert!(!paren_json.contains("pw_hidden"));
        assert!(paren_json.contains("[REDACTED]"));
    }

    #[test]
    fn secret_string_constant_time_equality() {
        assert_eq!(SecretString::new(""), SecretString::new(""));
        assert_eq!(
            SecretString::new("alpha-123"),
            SecretString::new("alpha-123")
        );
        assert_ne!(
            SecretString::new("alpha-123"),
            SecretString::new("alpha-124")
        );
        assert_ne!(
            SecretString::new("alpha-123"),
            SecretString::new("alpha-12")
        );
        assert_ne!(SecretString::new(""), SecretString::new("x"));
    }

    #[test]
    fn redacts_prefixed_api_keys_auth_headers_raw_kv_non_http_schemes_and_telegram_tokens() {
        let audit = redact_audit_detail(
            r#"config_patch:{"media":{"tmdb_api_key":"TMDB_SEC"},"web":{"torznab_api_key":"TZ_SEC"},"headers":{"Authorization":"Bearer AUTH_TOK","X-Api-Key":"HDR_KEY","Cookie":"sid=COOKIE_VAL","X-Plex-Token":"PLEX_TOK"}}"#,
        );
        for leaked in [
            "TMDB_SEC",
            "TZ_SEC",
            "AUTH_TOK",
            "HDR_KEY",
            "COOKIE_VAL",
            "PLEX_TOK",
        ] {
            assert!(
                !audit.contains(leaked),
                "expected '{leaked}' redacted in audit detail: {audit}"
            );
        }

        let prose = redact_text_secrets(
            "api_key=RAW_API password=RAW_PW token=RAW_TOK secret=RAW_SEC Authorization: Bearer HDR_BEARER\nX-Api-Key: RAW_XKEY\nrtsp://u1:p1@cam.local/live rtmp://u2:p2@ingest.local/app nntp://u3:p3@news.example:563 wss://u4:p4@ws.example/feed https://api.telegram.org/bot123456789:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw/sendMessage",
        );
        for leaked in [
            "RAW_API",
            "RAW_PW",
            "RAW_TOK",
            "RAW_SEC",
            "HDR_BEARER",
            "RAW_XKEY",
            "p1@",
            "p2@",
            "p3@",
            "p4@",
            "123456789:AAHdqTcvCH1vGWJxfSeofSAs0K5PALDsaw",
        ] {
            assert!(
                !prose.contains(leaked),
                "expected '{leaked}' redacted in prose: {prose}"
            );
        }
        assert!(prose.contains("bot[REDACTED]"));
        assert_eq!(redact_text_secrets(&prose), prose);
        assert_eq!(redact_url_secrets("non-url prose"), "[REDACTED_URL]");
    }

    #[test]
    fn redacts_scap1_svch1_and_cap1_tokens_across_all_surfaces() {
        let lease = "scap1.eyJhbGciOiJlZDI1NTE5LXYxIn0_leaseSecret123";
        let voucher = "svch1.eyJ2b3VjaGVyX2lkIjoiMTIzNCJ9_voucherSecret456";
        let cap = "cap1.eyJjbGFpbXMiOnt9fQ_capSecret789";

        let prose = redact_text_secrets(&format!("lease={lease} voucher={voucher} cap={cap}"));
        for secret in ["leaseSecret123", "voucherSecret456", "capSecret789"] {
            assert!(!prose.contains(secret), "leaked {secret} in {prose}");
        }
        assert!(prose.contains("scap1.[REDACTED]"));
        assert!(prose.contains("svch1.[REDACTED]"));
        assert!(prose.contains("cap1.[REDACTED]"));
        assert_eq!(redact_text_secrets(&prose), prose);

        let url = redact_url_secrets(&format!(
            "https://swarm.example/renew?lease={lease}&voucher={voucher}&cap={cap}"
        ));
        for secret in ["leaseSecret123", "voucherSecret456", "capSecret789"] {
            assert!(!url.contains(secret), "leaked {secret} in {url}");
        }
        assert_eq!(redact_url_secrets(&url), url);

        let mut payload = serde_json::json!({
            "nested": {
                "lease_blob": lease,
                "voucher_blob": voucher,
                "cap_blob": cap,
            },
            "note": format!("submitted {voucher}")
        });
        redact_json_secrets(&mut payload);
        let serialized = serde_json::to_string(&payload).unwrap();
        for secret in ["leaseSecret123", "voucherSecret456", "capSecret789"] {
            assert!(
                !serialized.contains(secret),
                "leaked {secret} in {serialized}"
            );
        }

        let audit = redact_audit_detail(&format!(r#"redeem:{{"code":"{voucher}","l":"{lease}"}}"#));
        assert!(!audit.contains("voucherSecret456"));
        assert!(!audit.contains("leaseSecret123"));
        assert!(audit.contains("svch1.[REDACTED]"));
        assert!(audit.contains("scap1.[REDACTED]"));
        assert_eq!(redact_audit_detail(&audit), audit);
    }
}
