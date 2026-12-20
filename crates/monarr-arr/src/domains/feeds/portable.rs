use super::{attr_value, FeedsDomain, RssFeedEngine, MAX_OPML_BODY_BYTES, MAX_OPML_OUTLINES};
use chrono::Utc;
use monarr_core::{MonarrError, Result};
use monarr_db::rusqlite::params;
use quick_xml::events::Event as XmlEvent;
use quick_xml::Reader;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};

const MAX_PORTABLE_URL_LEN: usize = 2048;

const SENSITIVE_PATH_TOKENS: &[&str] = &[
    "admin",
    "apikey",
    "auth",
    "bearer",
    "credential",
    "credentials",
    "internal",
    "jwt",
    "oauth",
    "passkey",
    "passwd",
    "password",
    "private",
    "secret",
    "session",
    "sig",
    "signature",
    "token",
];

#[derive(Debug, Clone)]
struct PortableOutline {
    feed_url: String,
    feed_kind: String,
}

#[derive(Debug, Default)]
struct ParsedPortableOpml {
    entries: Vec<PortableOutline>,
    omitted: usize,
}

fn is_uuid_like(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (idx, &b) in bytes.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if !b.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

fn has_sensitive_or_opaque_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    for forbidden in ["%00", "%2f", "%5c", "%2e%2e", "%3f", "%23", "%40"] {
        if lower.contains(forbidden) {
            return true;
        }
    }

    for seg in path.split('/').filter(|s| !s.is_empty()) {
        if seg == "." || seg == ".." {
            return true;
        }
        if seg.contains('=') || seg.contains(':') || seg.contains(';') || seg.contains('@') {
            return true;
        }

        let seg_lower = seg.to_ascii_lowercase();
        let sub_tokens: Vec<&str> = seg_lower
            .split(['-', '_', '.'])
            .filter(|t| !t.is_empty())
            .collect();
        if sub_tokens
            .iter()
            .any(|tok| SENSITIVE_PATH_TOKENS.contains(tok))
        {
            return true;
        }
        if seg_lower == "key"
            || (sub_tokens.contains(&"key")
                && sub_tokens
                    .iter()
                    .any(|t| matches!(*t, "api" | "pass" | "feed" | "rss" | "access")))
        {
            return true;
        }

        let stem = seg.rsplit_once('.').map(|(s, _)| s).unwrap_or(seg);
        if is_uuid_like(stem) {
            return true;
        }
        if stem.len() >= 16 && stem.chars().all(|c| c.is_ascii_hexdigit()) {
            return true;
        }
        if stem.len() >= 20
            && stem.chars().all(|c| c.is_ascii_alphanumeric())
            && stem.chars().any(|c| c.is_ascii_alphabetic())
            && stem.chars().any(|c| c.is_ascii_digit())
        {
            return true;
        }
    }

    false
}

/// Strict portable URL filter: requires public HTTP(S) without userinfo, query,
/// fragment, control characters, or sensitive/opaque path segments.
pub(super) fn sanitize_portable_feed_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_PORTABLE_URL_LEN {
        return None;
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '\\' | '<' | '>' | '"'))
    {
        return None;
    }
    if trimmed.contains('?') || trimmed.contains('#') {
        return None;
    }

    let parsed = FeedsDomain::validate_safe_feed_url(trimmed).ok()?;
    if parsed.cannot_be_a_base() {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return None;
    }
    if has_sensitive_or_opaque_path(parsed.path()) {
        return None;
    }

    Some(parsed.to_string())
}

pub(super) fn escape_xml_attr(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

fn map_opml_type_to_feed_kind(raw_type: Option<&str>) -> String {
    match raw_type.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("video_rss") => "video_rss".to_string(),
        Some("generic") => "generic".to_string(),
        Some("atom") => "atom".to_string(),
        _ => "podcast".to_string(),
    }
}

fn map_feed_kind_to_opml_type(feed_kind: &str) -> &'static str {
    match feed_kind.trim().to_ascii_lowercase().as_str() {
        "video_rss" => "video_rss",
        "generic" => "generic",
        "atom" => "atom",
        _ => "rss",
    }
}

fn parse_portable_opml(xml: &str) -> Result<ParsedPortableOpml> {
    if xml.len() > MAX_OPML_BODY_BYTES {
        return Err(MonarrError::Policy(format!(
            "OPML payload exceeds max size ({} > {MAX_OPML_BODY_BYTES})",
            xml.len()
        )));
    }
    if xml.trim().is_empty() {
        return Err(MonarrError::Config("empty OPML payload".into()));
    }

    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    let mut depth = 0usize;
    let mut saw_opml_open = false;
    let mut saw_opml_close = false;
    let mut saw_body_open = false;
    let mut saw_body_close = false;
    let mut in_opml = false;
    let mut in_body = false;
    let mut total_feed_outlines = 0usize;
    let mut seen_urls = HashSet::new();
    let mut parsed = ParsedPortableOpml::default();

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(XmlEvent::Start(ref e)) => {
                let local = String::from_utf8_lossy(e.name().as_ref())
                    .rsplit(':')
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                depth += 1;
                if depth == 1 {
                    if local != "opml" || saw_opml_open {
                        return Err(MonarrError::Config("invalid OPML root element".into()));
                    }
                    saw_opml_open = true;
                    in_opml = true;
                } else if in_opml && depth == 2 && local == "body" {
                    if saw_body_open {
                        return Err(MonarrError::Config("duplicate OPML body element".into()));
                    }
                    saw_body_open = true;
                    in_body = true;
                } else if in_body && local == "outline" {
                    if let Some(raw_url) = attr_value_including_empty(e, "xmlurl") {
                        total_feed_outlines += 1;
                        if total_feed_outlines > MAX_OPML_OUTLINES {
                            return Err(MonarrError::Policy(format!(
                                "OPML payload exceeds max outline limit ({MAX_OPML_OUTLINES})"
                            )));
                        }
                        if let Some(canonical) = sanitize_portable_feed_url(&raw_url) {
                            if seen_urls.insert(canonical.clone()) {
                                let type_attr = attr_value(e, "type");
                                parsed.entries.push(PortableOutline {
                                    feed_url: canonical,
                                    feed_kind: map_opml_type_to_feed_kind(type_attr.as_deref()),
                                });
                            }
                        } else {
                            parsed.omitted += 1;
                        }
                    }
                }
            }
            Ok(XmlEvent::Empty(ref e)) => {
                let local = String::from_utf8_lossy(e.name().as_ref())
                    .rsplit(':')
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if depth == 0 && local == "opml" {
                    return Err(MonarrError::Config("OPML document missing body".into()));
                } else if in_opml && depth == 1 && local == "body" {
                    if saw_body_open {
                        return Err(MonarrError::Config("duplicate OPML body element".into()));
                    }
                    saw_body_open = true;
                    saw_body_close = true;
                } else if in_body && local == "outline" {
                    if let Some(raw_url) = attr_value_including_empty(e, "xmlurl") {
                        total_feed_outlines += 1;
                        if total_feed_outlines > MAX_OPML_OUTLINES {
                            return Err(MonarrError::Policy(format!(
                                "OPML payload exceeds max outline limit ({MAX_OPML_OUTLINES})"
                            )));
                        }
                        if let Some(canonical) = sanitize_portable_feed_url(&raw_url) {
                            if seen_urls.insert(canonical.clone()) {
                                let type_attr = attr_value(e, "type");
                                parsed.entries.push(PortableOutline {
                                    feed_url: canonical,
                                    feed_kind: map_opml_type_to_feed_kind(type_attr.as_deref()),
                                });
                            }
                        } else {
                            parsed.omitted += 1;
                        }
                    }
                }
            }
            Ok(XmlEvent::End(ref e)) => {
                let local = String::from_utf8_lossy(e.name().as_ref())
                    .rsplit(':')
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if depth == 0 {
                    return Err(MonarrError::Config("malformed OPML XML".into()));
                }
                depth -= 1;
                if depth == 0 && local == "opml" {
                    saw_opml_close = true;
                    in_opml = false;
                } else if depth == 1 && local == "body" {
                    saw_body_close = true;
                    in_body = false;
                }
            }
            Ok(XmlEvent::Eof) => break,
            Err(_) => {
                // Static error avoids echoing untrusted input titles, URLs, or tokens.
                return Err(MonarrError::Config("invalid OPML XML".into()));
            }
            _ => {}
        }
        buf.clear();
    }

    if depth != 0 || !saw_opml_open || !saw_opml_close || !saw_body_open || !saw_body_close {
        return Err(MonarrError::Config(
            "malformed or truncated OPML XML".into(),
        ));
    }

    Ok(parsed)
}

fn attr_value_including_empty(
    e: &quick_xml::events::BytesStart<'_>,
    attr_name: &str,
) -> Option<String> {
    for attr in e.attributes().flatten() {
        let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
        if k == attr_name {
            let v = attr
                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .map(|c| c.into_owned())
                .unwrap_or_else(|_| String::from_utf8_lossy(&attr.value).to_string());
            return Some(v);
        }
    }
    None
}

pub(super) async fn export_opml(engine: &RssFeedEngine) -> Result<Value> {
    let rows: Vec<(String, String)> = engine
        .db
        .with_conn(|conn| {
            let mut stmt = conn
                .prepare("SELECT feed_url, feed_kind FROM rss_feeds ORDER BY id ASC")
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let iter = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let mut out = Vec::new();
            for row in iter {
                out.push(row.map_err(|e| MonarrError::Database(e.to_string()))?);
                if out.len() > MAX_OPML_OUTLINES {
                    return Err(MonarrError::Policy(format!(
                        "OPML export exceeds max outline limit ({MAX_OPML_OUTLINES})"
                    )));
                }
            }
            Ok(out)
        })
        .await?;

    let mut portable: BTreeMap<String, &'static str> = BTreeMap::new();
    let mut omitted = 0usize;
    for (feed_url, feed_kind) in rows {
        if let Some(canonical) = sanitize_portable_feed_url(&feed_url) {
            portable
                .entry(canonical)
                .or_insert_with(|| map_feed_kind_to_opml_type(&feed_kind));
        } else {
            omitted += 1;
        }
    }

    let mut xml = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<opml version=\"2.0\">\n  <head>\n    <title>Monarr Portable RSS Feeds</title>\n  </head>\n  <body>\n",
    );
    for (idx, (url, opml_type)) in portable.iter().enumerate() {
        let label = format!("Feed {}", idx + 1);
        let esc_type = escape_xml_attr(opml_type);
        let esc_label = escape_xml_attr(&label);
        let esc_url = escape_xml_attr(url);
        xml.push_str(&format!(
            "    <outline type=\"{esc_type}\" text=\"{esc_label}\" title=\"{esc_label}\" xmlUrl=\"{esc_url}\" />\n"
        ));
        if xml.len() > MAX_OPML_BODY_BYTES {
            return Err(MonarrError::Policy(format!(
                "OPML export exceeds max size ({MAX_OPML_BODY_BYTES} bytes)"
            )));
        }
    }
    xml.push_str("  </body>\n</opml>\n");
    if xml.len() > MAX_OPML_BODY_BYTES {
        return Err(MonarrError::Policy(format!(
            "OPML export exceeds max size ({MAX_OPML_BODY_BYTES} bytes)"
        )));
    }

    Ok(json!({
        "xml": xml,
        "count": portable.len(),
        "omitted": omitted,
    }))
}

pub(super) async fn portable_opml_import(
    engine: &RssFeedEngine,
    xml: &str,
    apply: bool,
) -> Result<Value> {
    let parsed = parse_portable_opml(xml)?;
    let count = parsed.entries.len();
    let omitted = parsed.omitted;

    if !apply {
        return Ok(json!({
            "dry_run": true,
            "count": count,
            "omitted": omitted,
            "inserted": 0,
        }));
    }

    let poll_interval_secs = engine.cfg.read().await.rss_poll_interval_secs.max(60);
    let entries = parsed.entries;
    let inserted = engine
        .db
        .with_conn(move |conn| {
            let tx = conn
                .transaction()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            let now = Utc::now().to_rfc3339();
            let mut inserted = 0usize;
            for entry in entries {
                let feed_id = format!(
                    "rss-{}",
                    &hex::encode(Sha256::digest(entry.feed_url.as_bytes()))[..16]
                );
                let exists: bool = tx
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM rss_feeds WHERE feed_url = ?1 OR id = ?2)",
                        params![entry.feed_url, feed_id],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                if exists {
                    continue;
                }
                let synthetic_title = format!("Feed {}", &feed_id[4..12]);
                tx.execute(
                    "INSERT INTO rss_feeds (
                        id, title, feed_url, feed_kind, enabled,
                        poll_interval_secs, created_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, ?6)",
                    params![
                        feed_id,
                        synthetic_title,
                        entry.feed_url,
                        entry.feed_kind,
                        poll_interval_secs as i64,
                        now,
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                inserted += 1;
            }
            tx.commit()
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(inserted)
        })
        .await?;

    Ok(json!({
        "dry_run": false,
        "count": count,
        "omitted": omitted,
        "inserted": inserted,
    }))
}
