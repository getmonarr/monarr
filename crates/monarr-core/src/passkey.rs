use crate::{mask_secret_hint, MonarrError, Result, SecretString};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::fmt;
use zeroize::Zeroizing;

pub const MAX_TORRENT_EXTRACT_BYTES: usize = 8 * 1024 * 1024;
const MAX_BENCODE_DEPTH: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PasskeyLocation {
    PathSegment,
    QueryParam,
}

/// Extracted tracker passkey wrapped in [`SecretString`] with a non-reversible masked hint.
/// Intentionally does not implement `Serialize` so raw passkeys can never be accidentally serialized.
#[derive(Clone)]
pub struct ExtractedPasskey {
    pub tracker_domain: String,
    pub suggested_key: String,
    pub suggested_label: String,
    pub passkey: SecretString,
    pub hint: String,
    pub location: PasskeyLocation,
}

impl fmt::Debug for ExtractedPasskey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExtractedPasskey")
            .field("tracker_domain", &self.tracker_domain)
            .field("suggested_key", &self.suggested_key)
            .field("suggested_label", &self.suggested_label)
            .field("passkey", &"[REDACTED]")
            .field("hint", &self.hint)
            .field("location", &self.location)
            .finish()
    }
}

/// Map a tracker hostname to its canonical vault slot key (`<tracker>.passkey`) and label.
pub fn canonical_passkey_slot(host: &str) -> (String, String) {
    let normalized = host.trim().trim_end_matches('.').to_ascii_lowercase();
    let known: &[(&[&str], &str, &str)] = &[
        (
            &["broadcasthe.net", "landof.tv"],
            "btn.passkey",
            "BTN Tracker Passkey",
        ),
        (&["passthepopcorn.me"], "ptp.passkey", "PTP Tracker Passkey"),
        (&["hdbits.org"], "hdbits.passkey", "HDBits Tracker Passkey"),
        (
            &["beyond-hd.me"],
            "bhd.passkey",
            "Beyond-HD Tracker Passkey",
        ),
        (
            &["blutopia.cc", "blutopia.xyz"],
            "blu.passkey",
            "Blutopia Tracker Passkey",
        ),
        (&["aither.cc"], "aither.passkey", "Aither Tracker Passkey"),
        (
            &["redacted.sh", "redacted.ch", "flacsfor.me"],
            "red.passkey",
            "Redacted Tracker Passkey",
        ),
        (
            &["orpheus.network"],
            "ops.passkey",
            "Orpheus Tracker Passkey",
        ),
        (
            &["morethantv.me"],
            "mtv.passkey",
            "MoreThanTV Tracker Passkey",
        ),
        (
            &["torrentleech.org", "tleechreload.org"],
            "tl.passkey",
            "TorrentLeech Tracker Passkey",
        ),
        (
            &[
                "iptorrents.com",
                "bgp.technology",
                "empirehost.me",
                "stackoverflow.tech",
            ],
            "ipt.passkey",
            "IPTorrents Tracker Passkey",
        ),
        (
            &["filelist.io"],
            "filelist.passkey",
            "FileList Tracker Passkey",
        ),
        (
            &["anthelion.me"],
            "ant.passkey",
            "Anthelion Tracker Passkey",
        ),
        (
            &["gazellegames.net"],
            "ggn.passkey",
            "GazelleGames Tracker Passkey",
        ),
        (
            &["myanonamouse.net"],
            "mam.passkey",
            "MyAnonamouse Tracker Passkey",
        ),
    ];

    for (domains, key, label) in known {
        if domains
            .iter()
            .any(|d| normalized == *d || normalized.ends_with(&format!(".{d}")))
        {
            return ((*key).to_string(), (*label).to_string());
        }
    }

    let mut stripped = normalized.as_str();
    for prefix in [
        "tracker.",
        "announce.",
        "www.",
        "ssl.",
        "t.",
        "pls.",
        "please.",
    ] {
        while let Some(rest) = stripped.strip_prefix(prefix) {
            stripped = rest;
        }
    }

    let labels: Vec<&str> = stripped.split('.').filter(|s| !s.is_empty()).collect();
    let main_label = if labels.len() >= 2 {
        labels[labels.len() - 2]
    } else {
        labels.first().copied().unwrap_or("tracker")
    };
    let mut slug: String = main_label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    slug = slug.trim_matches('-').to_string();
    if slug.is_empty() {
        slug = "tracker".to_string();
    }
    (format!("{slug}.passkey"), format!("{slug} Tracker Passkey"))
}

fn is_valid_passkey_candidate(val: &str, from_path_segment: bool) -> bool {
    let trimmed = val.trim();
    let min_len = if from_path_segment { 20 } else { 16 };
    if trimmed.len() < min_len || trimmed.len() > 128 {
        return false;
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    {
        return false;
    }
    if trimmed.contains('*') || trimmed.contains('•') {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    for bad in [
        "redacted",
        "placeholder",
        "example",
        "changeme",
        "your_passkey",
    ] {
        if lower.contains(bad) {
            return false;
        }
    }
    if from_path_segment {
        if matches!(
            lower.as_str(),
            "announce"
                | "announce.php"
                | "scrape"
                | "scrape.php"
                | "tracker"
                | "passkey"
                | "torrent"
                | "download"
        ) {
            return false;
        }
        let has_digit = trimmed.chars().any(|c| c.is_ascii_digit());
        let has_alpha = trimmed.chars().any(|c| c.is_ascii_alphabetic());
        let is_pure_hex_24 = trimmed.len() >= 24 && trimmed.chars().all(|c| c.is_ascii_hexdigit());
        if !(is_pure_hex_24 || (has_digit && has_alpha)) {
            return false;
        }
    }
    true
}

/// Extract a tracker passkey from an announce URL without ever exposing the raw URL or passkey in errors.
pub fn extract_passkey_from_announce_url(raw_url: &str) -> Result<ExtractedPasskey> {
    let parsed = url::Url::parse(raw_url.trim())
        .map_err(|_| MonarrError::Parse("invalid tracker announce URL".into()))?;
    match parsed.scheme().to_ascii_lowercase().as_str() {
        "http" | "https" | "udp" | "ws" | "wss" => {}
        _ => {
            return Err(MonarrError::Parse(
                "unsupported tracker announce URL scheme".into(),
            ));
        }
    }
    let host = parsed
        .host_str()
        .map(|h| h.trim_end_matches('.').to_ascii_lowercase())
        .filter(|h| !h.is_empty())
        .ok_or_else(|| MonarrError::Parse("announce URL is missing tracker host".into()))?;

    let mut found: Option<(String, PasskeyLocation)> = None;

    const QUERY_KEYS: &[&str] = &[
        "passkey",
        "torrent_pass",
        "authkey",
        "pid",
        "pk",
        "key",
        "token",
        "secret",
    ];
    for (k, v) in parsed.query_pairs() {
        let kl = k.to_ascii_lowercase();
        if QUERY_KEYS.iter().any(|allowed| kl == *allowed)
            && is_valid_passkey_candidate(v.as_ref(), false)
        {
            found = Some((v.trim().to_string(), PasskeyLocation::QueryParam));
            break;
        }
    }

    if found.is_none() {
        if let Some(segs) = parsed.path_segments() {
            for seg in segs {
                if let Some((k, v)) = seg.split_once('=') {
                    let kl = k.to_ascii_lowercase();
                    if QUERY_KEYS.iter().any(|allowed| kl == *allowed)
                        && is_valid_passkey_candidate(v, false)
                    {
                        found = Some((v.trim().to_string(), PasskeyLocation::QueryParam));
                        break;
                    }
                }
                if is_valid_passkey_candidate(seg, true) {
                    found = Some((seg.trim().to_string(), PasskeyLocation::PathSegment));
                    break;
                }
            }
        }
    }

    let (raw_passkey, location) = found.ok_or_else(|| {
        MonarrError::Parse(format!(
            "no passkey token detected in announce URL for tracker '{host}'"
        ))
    })?;

    let passkey_z = Zeroizing::new(raw_passkey);
    let hint = mask_secret_hint(&passkey_z);
    let (suggested_key, suggested_label) = canonical_passkey_slot(&host);

    Ok(ExtractedPasskey {
        tracker_domain: host,
        suggested_key,
        suggested_label,
        passkey: SecretString::new(passkey_z.as_str()),
        hint,
        location,
    })
}

fn read_bencode_byte_string<'a>(bytes: &'a [u8], pos: &mut usize) -> Result<&'a [u8]> {
    let start = *pos;
    let colon_rel = bytes[*pos..]
        .iter()
        .position(|&b| b == b':')
        .ok_or_else(|| MonarrError::Parse("invalid bencode byte string length".into()))?;
    let len_bytes = &bytes[start..start + colon_rel];
    let len_str = std::str::from_utf8(len_bytes)
        .map_err(|_| MonarrError::Parse("invalid bencode length".into()))?;
    if len_str.is_empty() || !len_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(MonarrError::Parse("invalid bencode length digits".into()));
    }
    if len_str.len() > 1 && len_str.starts_with('0') {
        return Err(MonarrError::Parse("leading zero in bencode length".into()));
    }
    let len: usize = len_str
        .parse()
        .map_err(|_| MonarrError::Parse("bencode length overflow".into()))?;
    let data_start = start + colon_rel + 1;
    let data_end = data_start
        .checked_add(len)
        .ok_or_else(|| MonarrError::Parse("bencode slice overflow".into()))?;
    if data_end > bytes.len() {
        return Err(MonarrError::Parse("truncated bencode byte string".into()));
    }
    *pos = data_end;
    Ok(&bytes[data_start..data_end])
}

fn skip_bencode_value(bytes: &[u8], pos: &mut usize, depth: usize) -> Result<()> {
    if depth > MAX_BENCODE_DEPTH {
        return Err(MonarrError::Parse(
            "bencode nesting exceeds depth limit".into(),
        ));
    }
    let &tag = bytes
        .get(*pos)
        .ok_or_else(|| MonarrError::Parse("unexpected EOF in bencode".into()))?;
    match tag {
        b'i' => {
            *pos += 1;
            let end_rel = bytes[*pos..]
                .iter()
                .position(|&b| b == b'e')
                .ok_or_else(|| MonarrError::Parse("unterminated bencode integer".into()))?;
            if end_rel == 0 {
                return Err(MonarrError::Parse("empty bencode integer".into()));
            }
            *pos += end_rel + 1;
            Ok(())
        }
        b'l' => {
            *pos += 1;
            while *pos < bytes.len() && bytes[*pos] != b'e' {
                skip_bencode_value(bytes, pos, depth + 1)?;
            }
            if *pos >= bytes.len() {
                return Err(MonarrError::Parse("unterminated bencode list".into()));
            }
            *pos += 1;
            Ok(())
        }
        b'd' => {
            *pos += 1;
            while *pos < bytes.len() && bytes[*pos] != b'e' {
                let _key = read_bencode_byte_string(bytes, pos)?;
                skip_bencode_value(bytes, pos, depth + 1)?;
            }
            if *pos >= bytes.len() {
                return Err(MonarrError::Parse("unterminated bencode dict".into()));
            }
            *pos += 1;
            Ok(())
        }
        b'0'..=b'9' => {
            let _ = read_bencode_byte_string(bytes, pos)?;
            Ok(())
        }
        _ => Err(MonarrError::Parse("invalid bencode tag".into())),
    }
}

fn read_announce_list(bytes: &[u8], pos: &mut usize, depth: usize) -> Result<Vec<SecretString>> {
    if depth > MAX_BENCODE_DEPTH {
        return Err(MonarrError::Parse(
            "bencode nesting exceeds depth limit".into(),
        ));
    }
    if bytes.get(*pos) != Some(&b'l') {
        skip_bencode_value(bytes, pos, depth)?;
        return Ok(Vec::new());
    }
    *pos += 1;
    let mut urls = Vec::new();
    while *pos < bytes.len() && bytes[*pos] != b'e' {
        match bytes[*pos] {
            b'l' => {
                *pos += 1;
                while *pos < bytes.len() && bytes[*pos] != b'e' {
                    if matches!(bytes.get(*pos), Some(b'0'..=b'9')) {
                        let raw = read_bencode_byte_string(bytes, pos)?;
                        if let Ok(s) = std::str::from_utf8(raw) {
                            let trimmed = s.trim();
                            if !trimmed.is_empty() {
                                urls.push(SecretString::new(trimmed));
                            }
                        }
                    } else {
                        skip_bencode_value(bytes, pos, depth + 2)?;
                    }
                }
                if *pos >= bytes.len() {
                    return Err(MonarrError::Parse(
                        "unterminated bencode announce tier".into(),
                    ));
                }
                *pos += 1;
            }
            b'0'..=b'9' => {
                let raw = read_bencode_byte_string(bytes, pos)?;
                if let Ok(s) = std::str::from_utf8(raw) {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() {
                        urls.push(SecretString::new(trimmed));
                    }
                }
            }
            _ => {
                skip_bencode_value(bytes, pos, depth + 1)?;
            }
        }
    }
    if *pos >= bytes.len() {
        return Err(MonarrError::Parse(
            "unterminated bencode announce-list".into(),
        ));
    }
    *pos += 1;
    Ok(urls)
}

/// Extract raw `announce` and `announce-list` URLs from a `.torrent` metainfo payload without
/// allocating or UTF-8-decoding skipped binary `info.pieces` data.
pub fn extract_announce_urls_from_torrent(bytes: &[u8]) -> Result<Vec<SecretString>> {
    if bytes.is_empty() {
        return Err(MonarrError::Parse("empty .torrent payload".into()));
    }
    if bytes.len() > MAX_TORRENT_EXTRACT_BYTES {
        return Err(MonarrError::Parse(format!(
            ".torrent payload exceeds {MAX_TORRENT_EXTRACT_BYTES} byte limit"
        )));
    }
    if bytes.first() != Some(&b'd') {
        return Err(MonarrError::Parse(
            "invalid .torrent metainfo header".into(),
        ));
    }

    let mut pos = 1usize;
    let mut urls = Vec::new();
    while pos < bytes.len() && bytes[pos] != b'e' {
        let key = read_bencode_byte_string(bytes, &mut pos)?;
        if key == b"announce" && matches!(bytes.get(pos), Some(b'0'..=b'9')) {
            let raw = read_bencode_byte_string(bytes, &mut pos)?;
            if let Ok(s) = std::str::from_utf8(raw) {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    urls.push(SecretString::new(trimmed));
                }
            }
        } else if key == b"announce-list" {
            let mut tier_urls = read_announce_list(bytes, &mut pos, 1)?;
            urls.append(&mut tier_urls);
        } else {
            skip_bencode_value(bytes, &mut pos, 1)?;
        }
    }
    if pos >= bytes.len() {
        return Err(MonarrError::Parse(
            "unterminated .torrent dictionary".into(),
        ));
    }
    Ok(urls)
}

/// Extract deduplicated tracker passkeys from a raw `.torrent` byte slice.
pub fn extract_passkeys_from_torrent(bytes: &[u8]) -> Result<Vec<ExtractedPasskey>> {
    let urls = extract_announce_urls_from_torrent(bytes)?;
    if urls.is_empty() {
        return Err(MonarrError::Parse(
            ".torrent file contains no announce URLs".into(),
        ));
    }

    let mut out: Vec<ExtractedPasskey> = Vec::new();
    for url in urls {
        if let Ok(item) = extract_passkey_from_announce_url(url.expose_secret()) {
            let duplicate = out.iter().any(|existing| {
                existing.suggested_key == item.suggested_key
                    && existing.tracker_domain == item.tracker_domain
                    && existing.passkey == item.passkey
            });
            if !duplicate {
                out.push(item);
            }
        }
    }

    if out.is_empty() {
        return Err(MonarrError::Parse(
            "no private tracker passkeys found in .torrent announce URLs".into(),
        ));
    }
    Ok(out)
}

/// Decode a base64-encoded `.torrent` payload into a zeroizing buffer and extract passkeys.
pub fn extract_passkeys_from_torrent_base64(encoded: &str) -> Result<Vec<ExtractedPasskey>> {
    let trimmed = encoded.trim();
    let payload = trimmed
        .split_once(";base64,")
        .map(|(_, rest)| rest.trim())
        .unwrap_or(trimmed);
    if payload.is_empty() {
        return Err(MonarrError::Parse("empty base64 .torrent payload".into()));
    }
    if payload.len() > MAX_TORRENT_EXTRACT_BYTES * 2 {
        return Err(MonarrError::Parse(
            "base64 .torrent payload exceeds size limit".into(),
        ));
    }
    let decoded = Zeroizing::new(
        base64::engine::general_purpose::STANDARD
            .decode(payload)
            .map_err(|_| MonarrError::Parse("invalid base64 .torrent payload".into()))?,
    );
    extract_passkeys_from_torrent(&decoded)
}

/// Encode raw `.torrent` bytes into a zeroizing standard base64 string (used by CLI transport).
pub fn encode_torrent_bytes_base64(bytes: &[u8]) -> Result<Zeroizing<String>> {
    if bytes.is_empty() {
        return Err(MonarrError::Parse("empty .torrent payload".into()));
    }
    if bytes.len() > MAX_TORRENT_EXTRACT_BYTES {
        return Err(MonarrError::Parse(format!(
            ".torrent payload exceeds {MAX_TORRENT_EXTRACT_BYTES} byte limit"
        )));
    }
    Ok(Zeroizing::new(
        base64::engine::general_purpose::STANDARD.encode(bytes),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bstr(s: &[u8]) -> Vec<u8> {
        let mut out = format!("{}:", s.len()).into_bytes();
        out.extend_from_slice(s);
        out
    }

    #[test]
    fn extracts_btn_path_passkey_and_redacts_debug() {
        let secret_pk = "a1b2c3d4e5f60718293a4b5c6d7e8f90";
        let url = format!("https://landof.tv/{secret_pk}/announce");
        let extracted = extract_passkey_from_announce_url(&url).unwrap();
        assert_eq!(extracted.tracker_domain, "landof.tv");
        assert_eq!(extracted.suggested_key, "btn.passkey");
        assert_eq!(extracted.suggested_label, "BTN Tracker Passkey");
        assert_eq!(extracted.passkey.expose_secret(), secret_pk);
        assert_eq!(extracted.hint, "••••8f90");
        assert_eq!(extracted.location, PasskeyLocation::PathSegment);

        let dbg = format!("{extracted:?}");
        assert!(!dbg.contains(secret_pk));
        assert!(dbg.contains("REDACTED"));
        assert!(dbg.contains("••••8f90"));
    }

    #[test]
    fn extracts_query_passkey_and_unknown_tracker_slug() {
        let pk_a = "AbCdEf1234567890GhIjKlMnOpQrStUv";
        let a = extract_passkey_from_announce_url(&format!(
            "https://please.passthepopcorn.me:443/announce.php?passkey={pk_a}&ssl=1"
        ))
        .unwrap();
        assert_eq!(a.suggested_key, "ptp.passkey");
        assert_eq!(a.location, PasskeyLocation::QueryParam);
        assert_eq!(a.hint, "••••StUv");

        let pk_b = "9876543210fedcba9876543210fedcba";
        let b = extract_passkey_from_announce_url(&format!(
            "https://tracker.custompriv.org/announce?torrent_pass={pk_b}"
        ))
        .unwrap();
        assert_eq!(b.tracker_domain, "tracker.custompriv.org");
        assert_eq!(b.suggested_key, "custompriv.passkey");
        assert_eq!(b.suggested_label, "custompriv Tracker Passkey");
        assert_eq!(b.passkey.expose_secret(), pk_b);
    }

    #[test]
    fn extracts_passkey_from_bencode_torrent_with_binary_pieces_and_base64() {
        let pk_btn = "0123456789abcdef0123456789abrt6w";
        let pk_ptp = "fedcba9876543210fedcba987654abcd";
        let announce = format!("https://landof.tv/{pk_btn}/announce");
        let backup = format!("https://passthepopcorn.me/{pk_ptp}/announce");

        let mut torrent = Vec::new();
        torrent.push(b'd');
        torrent.extend_from_slice(&bstr(b"announce"));
        torrent.extend_from_slice(&bstr(announce.as_bytes()));
        torrent.extend_from_slice(&bstr(b"announce-list"));
        torrent.push(b'l');
        torrent.push(b'l');
        torrent.extend_from_slice(&bstr(announce.as_bytes()));
        torrent.push(b'e');
        torrent.push(b'l');
        torrent.extend_from_slice(&bstr(backup.as_bytes()));
        torrent.push(b'e');
        torrent.push(b'e');
        torrent.extend_from_slice(&bstr(b"info"));
        torrent.push(b'd');
        torrent.extend_from_slice(&bstr(b"length"));
        torrent.extend_from_slice(b"i1024e");
        torrent.extend_from_slice(&bstr(b"name"));
        torrent.extend_from_slice(&bstr(b"Show.S01E01.mkv"));
        torrent.extend_from_slice(&bstr(b"pieces"));
        torrent.extend_from_slice(&bstr(&[0xff, 0x00, 0xfe, 0x80, 0x99, 0xaa, 0x01, 0x02]));
        torrent.push(b'e');
        torrent.push(b'e');

        let b64 = encode_torrent_bytes_base64(&torrent).unwrap();
        let extracted = extract_passkeys_from_torrent_base64(&b64).unwrap();
        assert_eq!(extracted.len(), 2);
        assert_eq!(extracted[0].suggested_key, "btn.passkey");
        assert_eq!(extracted[0].hint, "••••rt6w");
        assert_eq!(extracted[1].suggested_key, "ptp.passkey");
        assert_eq!(extracted[1].hint, "••••abcd");
    }

    #[test]
    fn rejects_masked_public_and_malformed_inputs_without_echoing_input() {
        let masked_url = "https://landof.tv/REDACTED_KEY/announce?passkey=********";
        assert!(extract_passkey_from_announce_url(masked_url).is_err());

        let public_url = "udp://tracker.opentrackr.org:1337/announce";
        let err = extract_passkey_from_announce_url(public_url).unwrap_err();
        assert!(!err.to_string().contains("udp://"));

        let mut deep = vec![b'd'];
        deep.extend_from_slice(&bstr(b"nested"));
        deep.extend(std::iter::repeat_n(b'l', MAX_BENCODE_DEPTH + 4));
        deep.extend(std::iter::repeat_n(b'e', MAX_BENCODE_DEPTH + 4));
        deep.push(b'e');
        assert!(extract_passkeys_from_torrent(&deep).is_err());
    }
}
