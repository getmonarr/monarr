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
/// before emitting them in logs, error messages, or API/MCP responses.
pub fn redact_url_secrets(raw_url: &str) -> String {
    let Ok(mut parsed) = url::Url::parse(raw_url) else {
        return "[REDACTED_URL]".to_string();
    };

    if parsed.password().is_some() {
        let _ = parsed.set_password(Some("REDACTED"));
    }

    // Redact sensitive query parameters.
    let sensitive_keys = [
        "apikey",
        "api_key",
        "passkey",
        "authkey",
        "torrent_pass",
        "irckey",
        "irc_key",
        "cableguy",
        "token",
        "key",
        "secret",
        "password",
        "pid",
        "auth",
    ];
    let pairs: Vec<(String, String)> = parsed
        .query_pairs()
        .map(|(k, v)| {
            let kl = k.to_ascii_lowercase();
            if sensitive_keys.iter().any(|s| {
                kl == *s
                    || kl.contains("passkey")
                    || kl.contains("token")
                    || kl.contains("irckey")
                    || kl.contains("authkey")
                    || kl.contains("torrent_pass")
            }) {
                (k.into_owned(), "REDACTED".to_string())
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

    // Redact long hex/alnum passkey path segments common in private tracker announce URLs:
    // e.g. https://tracker.example/announce/<32+ hex chars> or /<32+ hex>/announce
    let redacted_segments: Vec<String> = parsed
        .path_segments()
        .map(|segs| {
            segs.map(|seg| {
                if seg.len() >= 24 && seg.chars().all(|c| c.is_ascii_alphanumeric()) {
                    "REDACTED_KEY".to_string()
                } else {
                    seg.to_string()
                }
            })
            .collect()
        })
        .unwrap_or_default();
    if !redacted_segments.is_empty() {
        parsed.set_path(&format!("/{}", redacted_segments.join("/")));
    }

    parsed.to_string()
}

/// Redact only `http://` / `https://` URL spans embedded inside prose error messages or logs,
/// keeping HTTP status codes, hostnames, and diagnostic error text intact.
pub fn redact_embedded_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find("http://").or_else(|| rest.find("https://")) {
        let (http_pos, https_pos) = (rest.find("http://"), rest.find("https://"));
        let start = match (http_pos, https_pos) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => pos,
        };
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | ')' | ']' | '>' | ','))
            .unwrap_or(after.len());
        let url_span = &after[..end];
        out.push_str(&redact_url_secrets(url_span));
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// Recursively redact secret fields (`passkey`, `authkey`, `torrent_pass`, `api_key`, `irc_key`,
/// `password`, `token`, `secret`), credentialed URLs, and email addresses inside arbitrary JSON payloads.
pub fn redact_json_secrets(val: &mut serde_json::Value) {
    const SECRET_KEYS: &[&str] = &[
        "key",
        "passkey",
        "torrent_pass",
        "authkey",
        "api_key",
        "apikey",
        "irc_key",
        "irckey",
        "cableguy",
        "password",
        "secret",
        "token",
        "nickserv_password",
        "invite_command",
    ];
    match val {
        serde_json::Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                let kl = k.to_ascii_lowercase();
                let is_secret_key = SECRET_KEYS.iter().any(|sk| kl == *sk)
                    || kl.contains("passkey")
                    || kl.contains("authkey")
                    || kl.contains("torrent_pass")
                    || kl.contains("irckey")
                    || kl.contains("irc_key")
                    || kl.ends_with("_secret")
                    || kl.ends_with("_password")
                    || kl.ends_with("_token");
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
            if lower.starts_with("http://")
                || lower.starts_with("https://")
                || lower.contains("passkey=")
                || lower.contains("authkey=")
                || lower.contains("torrent_pass=")
                || lower.contains("apikey=")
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
}
