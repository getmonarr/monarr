use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use zeroize::{Zeroize, ZeroizeOnDrop};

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
        // Constant-length XOR check to reduce trivial timing leakage.
        let a = self.0.as_bytes();
        let b = other.0.as_bytes();
        if a.len() != b.len() {
            return false;
        }
        let mut diff = 0u8;
        for (x, y) in a.iter().zip(b.iter()) {
            diff |= x ^ y;
        }
        diff == 0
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
            serializer.serialize_str("")
        } else {
            serializer.serialize_str("[REDACTED]")
        }
    }
}

impl<'de> Deserialize<'de> for SecretString {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Ok(Self(raw))
    }
}

/// Redact passkeys, API keys, auth tokens, and userinfo from tracker/indexer URLs
/// (including `http://`, `https://`, `udp://`, and percent-encoded `magnet:?` tracker URLs)
/// before emitting them in logs, error messages, or API/MCP responses.
pub fn redact_url_secrets(raw_url: &str) -> String {
    redact_url_secrets_inner(raw_url, 0)
}

fn redact_url_secrets_inner(raw_url: &str, depth: u8) -> String {
    if depth > 2 {
        return "[REDACTED_URL]".to_string();
    }
    let Ok(mut parsed) = url::Url::parse(raw_url) else {
        return "[REDACTED_URL]".to_string();
    };
    let is_magnet = parsed.scheme().eq_ignore_ascii_case("magnet");

    if parsed.password().is_some() {
        let _ = parsed.set_password(Some("REDACTED"));
    }
    let uname = parsed.username();
    if !uname.is_empty()
        && (parsed.password().is_some()
            || (uname.len() >= 12
                && uname
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                && (uname.len() >= 16
                    || uname.bytes().any(|b| b.is_ascii_digit())
                    || uname.contains('_')
                    || uname.contains('-'))))
    {
        let _ = parsed.set_username("REDACTED");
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

        // 2. Generic >=20-char token path segment redaction.
        for seg in &mut redacted_segments {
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

        if !redacted_segments.is_empty() {
            parsed.set_path(&format!("/{}", redacted_segments.join("/")));
        }
    }

    parsed.to_string()
}

fn find_url_start(text: &str) -> Option<(usize, bool)> {
    let bytes = text.as_bytes();
    for i in 0..bytes.len() {
        let rem = &bytes[i..];
        if (rem.len() >= 7 && rem[..7].eq_ignore_ascii_case(b"http://"))
            || (rem.len() >= 8 && rem[..8].eq_ignore_ascii_case(b"https://"))
            || (rem.len() >= 6 && rem[..6].eq_ignore_ascii_case(b"udp://"))
        {
            return Some((i, false));
        }
        if rem.len() >= 8 && rem[..8].eq_ignore_ascii_case(b"magnet:?") {
            return Some((i, true));
        }
    }
    None
}

/// Redact `http://`, `https://`, `udp://`, and `magnet:?` URL spans embedded inside prose error
/// messages or logs, keeping HTTP status codes, hostnames, and diagnostic error text intact.
pub fn redact_embedded_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((start, is_magnet)) = find_url_start(rest) {
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        let end = after
            .find(|c: char| {
                c.is_whitespace()
                    || matches!(c, '\'' | '"' | ')' | ']' | '>')
                    || (!is_magnet && c == ',')
            })
            .unwrap_or(after.len());
        let url_span = &after[..end];
        out.push_str(&redact_url_secrets(url_span));
        rest = &after[end..];
    }
    out.push_str(rest);
    out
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

/// Recursively redact secret fields (`passkey`, `authkey`, `torrent_pass`, `api_key`, `irc_key`,
/// `session_key`, `password`, `token`, `secret`), credentialed URLs, and email addresses inside
/// arbitrary JSON payloads while preserving non-secret `DialSpec.key` identifiers.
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
                let is_exempt_dial_key = dial_spec && kl == "key";
                let is_secret_key = !is_exempt_dial_key
                    && (SECRET_KEYS.iter().any(|sk| kl == *sk)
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
            if (lower.starts_with("http://")
                || lower.starts_with("https://")
                || lower.starts_with("udp://")
                || lower.starts_with("magnet:?"))
                && !s.chars().any(char::is_whitespace)
            {
                *s = redact_url_secrets(s);
            } else if lower.contains("http://")
                || lower.contains("https://")
                || lower.contains("udp://")
                || lower.contains("magnet:?")
            {
                *s = redact_embedded_urls(s);
            } else if lower.contains("passkey=")
                || lower.contains("authkey=")
                || lower.contains("torrent_pass=")
                || lower.contains("apikey=")
                || lower.contains("rsskey=")
                || lower.contains("rss_key=")
                || lower.contains("apiuser=")
                || lower.contains("api_user=")
                || lower.contains("client_secret=")
            {
                *s = redact_url_secrets(s);
            }
        }
        _ => {}
    }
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
}
