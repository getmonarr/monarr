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
            if sensitive_keys
                .iter()
                .any(|s| kl == *s || kl.contains("passkey") || kl.contains("token"))
            {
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
        let raw = "https://tracker.example.org/0123456789abcdef0123456789abcdef/announce?apikey=mysecret&passkey=abc123&t=search";
        let clean = redact_url_secrets(raw);
        assert!(!clean.contains("0123456789abcdef"));
        assert!(!clean.contains("mysecret"));
        assert!(!clean.contains("abc123"));
        assert!(clean.contains("REDACTED_KEY"));
        assert!(clean.contains("t=search"));
    }
}
