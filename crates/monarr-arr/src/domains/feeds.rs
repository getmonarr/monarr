use crate::domains::youtube::YouTubeEngine;
use crate::{sanitize_path_segment, ArrEcosystemRegistry};
use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_core::{
    ArrCatalogDomain, ArrModuleMeta, CatalogItem, CatalogNode, DomainScoreResult, ExternalIdRef,
    Module, ModuleId, ReleaseGateStatus, Result, SearchQuery,
};
use monarr_scoring::{evaluate_release, QualityProfile};
use quick_xml::events::Event as XmlEvent;
use quick_xml::Reader;
use serde::{Deserialize, Serialize};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;
use tracing::debug;
use url::{Host, Url};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedFeedEntry {
    pub title: String,
    pub media_url: String,
    pub published_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedEnclosureItem {
    pub title: String,
    pub media_url: String,
    pub mime_type: Option<String>,
    pub byte_length: Option<u64>,
    pub guid: Option<String>,
    pub published_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YouTubeAtomEntry {
    pub video_id: String,
    pub title: String,
    pub url: String,
    pub published_at: Option<DateTime<Utc>>,
    pub thumbnail_url: Option<String>,
    pub description: Option<String>,
    pub is_short: bool,
}

pub struct FeedsDomain;

impl FeedsDomain {
    /// Validate that a feed item/enclosure link is an explicit `http://` or `https://` URL
    /// with no embedded credentials and no loopback/private/link-local IP host literals.
    pub fn validate_safe_feed_url(raw: &str) -> std::result::Result<Url, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("empty feed link".to_string());
        }
        let parsed = Url::parse(trimmed).map_err(|e| format!("invalid URL: {e}"))?;
        match parsed.scheme() {
            "http" | "https" => {}
            other => return Err(format!("unsupported URL scheme '{other}'")),
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err("credentials embedded in feed URL are rejected".to_string());
        }
        let Some(host) = parsed.host() else {
            return Err("feed URL missing host".to_string());
        };
        match host {
            Host::Domain(dom) => {
                let lower = dom.to_ascii_lowercase();
                if lower == "localhost"
                    || lower.ends_with(".localhost")
                    || lower.ends_with(".local")
                    || lower.ends_with(".internal")
                {
                    return Err(format!("disallowed local feed host '{dom}'"));
                }
            }
            Host::Ipv4(v4) => {
                if is_disallowed_ipv4(v4) {
                    return Err(format!("disallowed IPv4 host '{v4}'"));
                }
            }
            Host::Ipv6(v6) => {
                if is_disallowed_ipv6(v6) {
                    return Err(format!("disallowed IPv6 host '{v6}'"));
                }
            }
        }
        Ok(parsed)
    }

    pub fn is_safe_feed_url(raw: &str) -> bool {
        Self::validate_safe_feed_url(raw).is_ok()
    }

    /// Parse RSS 2.0 / Atom channel or podcast feeds (YouTube Atom, Podgrab RSS enclosures),
    /// filtering out unsafe/non-HTTP(S) links.
    pub fn parse_feed_xml(xml: &str) -> Vec<ParsedFeedEntry> {
        Self::parse_feed_items_detailed(xml)
            .into_iter()
            .map(|item| ParsedFeedEntry {
                title: item.title,
                media_url: item.media_url,
                published_at: item.published_at,
            })
            .collect()
    }

    /// Parse RSS 2.0 `<enclosure>` and Atom `<link rel="enclosure">` items with MIME type,
    /// byte length, GUID, publication timestamp, and safe link validation.
    pub fn parse_feed_items_detailed(xml: &str) -> Vec<FeedEnclosureItem> {
        let mut reader = Reader::from_str(xml);
        reader.config_mut().trim_text(false);
        let mut entries = Vec::new();
        let mut in_entry = false;
        let mut cur_tag = String::new();
        let mut title = String::new();
        let mut enclosure_url = String::new();
        let mut fallback_url = String::new();
        let mut mime_type: Option<String> = None;
        let mut byte_length: Option<u64> = None;
        let mut guid = String::new();
        let mut published_at: Option<DateTime<Utc>> = None;
        let mut buf = Vec::new();

        let capture_media_attrs = |name: &str,
                                   e: &quick_xml::events::BytesStart<'_>,
                                   enclosure_url: &mut String,
                                   fallback_url: &mut String,
                                   mime_type: &mut Option<String>,
                                   byte_length: &mut Option<u64>| {
            if name == "enclosure" || name == "content" {
                let mut url_val: Option<String> = None;
                let mut typ_val: Option<String> = None;
                let mut len_val: Option<u64> = None;
                for attr in e.attributes().flatten() {
                    let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                    let v = attr
                        .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                        .map(|c| c.into_owned())
                        .unwrap_or_else(|_| String::from_utf8_lossy(&attr.value).to_string());
                    match k.as_str() {
                        "url" => url_val = Some(v),
                        "type" => typ_val = Some(v),
                        "length" | "filesize" => len_val = v.trim().parse::<u64>().ok(),
                        _ => {}
                    }
                }
                if let Some(u) = url_val {
                    if name == "enclosure" || enclosure_url.is_empty() {
                        *enclosure_url = u;
                        if typ_val.is_some() {
                            *mime_type = typ_val;
                        }
                        if len_val.is_some() {
                            *byte_length = len_val;
                        }
                    }
                }
            } else if name == "link" {
                let mut rel = String::new();
                let mut href: Option<String> = None;
                let mut typ_val: Option<String> = None;
                let mut len_val: Option<u64> = None;
                for attr in e.attributes().flatten() {
                    let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                    let v = attr
                        .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                        .map(|c| c.into_owned())
                        .unwrap_or_else(|_| String::from_utf8_lossy(&attr.value).to_string());
                    match k.as_str() {
                        "rel" => rel = v.trim().to_ascii_lowercase(),
                        "href" => href = Some(v),
                        "type" => typ_val = Some(v),
                        "length" => len_val = v.trim().parse::<u64>().ok(),
                        _ => {}
                    }
                }
                if let Some(h) = href {
                    if rel == "enclosure" {
                        *enclosure_url = h;
                        if typ_val.is_some() {
                            *mime_type = typ_val;
                        }
                        if len_val.is_some() {
                            *byte_length = len_val;
                        }
                    } else if (rel.is_empty() || rel == "alternate") && fallback_url.is_empty() {
                        *fallback_url = h;
                    }
                }
            }
        };

        loop {
            match reader.read_event_into(&mut buf) {
                Ok(XmlEvent::Start(ref e)) => {
                    let name = String::from_utf8_lossy(e.name().as_ref())
                        .rsplit(':')
                        .next()
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if name == "item" || name == "entry" {
                        in_entry = true;
                        cur_tag.clear();
                        title.clear();
                        enclosure_url.clear();
                        fallback_url.clear();
                        mime_type = None;
                        byte_length = None;
                        guid.clear();
                        published_at = None;
                    } else if in_entry {
                        cur_tag = name.clone();
                        capture_media_attrs(
                            &name,
                            e,
                            &mut enclosure_url,
                            &mut fallback_url,
                            &mut mime_type,
                            &mut byte_length,
                        );
                    }
                }
                Ok(XmlEvent::Empty(ref e)) if in_entry => {
                    let name = String::from_utf8_lossy(e.name().as_ref())
                        .rsplit(':')
                        .next()
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    capture_media_attrs(
                        &name,
                        e,
                        &mut enclosure_url,
                        &mut fallback_url,
                        &mut mime_type,
                        &mut byte_length,
                    );
                }
                Ok(XmlEvent::Text(ref e)) if in_entry => {
                    let txt = e
                        .decode()
                        .map(|c| c.into_owned())
                        .unwrap_or_else(|_| String::from_utf8_lossy(e.as_ref()).to_string());
                    let trimmed = txt.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    match cur_tag.as_str() {
                        "title" => title.push_str(&txt),
                        "link" if fallback_url.is_empty() => fallback_url = trimmed.to_string(),
                        "guid" | "id" if guid.is_empty() => guid.push_str(trimmed),
                        "pubdate" | "published" | "updated" if published_at.is_none() => {
                            published_at = DateTime::parse_from_rfc2822(trimmed)
                                .or_else(|_| DateTime::parse_from_rfc3339(trimmed))
                                .ok()
                                .map(|d| d.with_timezone(&Utc));
                        }
                        _ => {}
                    }
                }
                Ok(XmlEvent::GeneralRef(ref e)) if in_entry => {
                    let resolved = if let Ok(Some(ch)) = e.resolve_char_ref() {
                        ch.to_string()
                    } else {
                        let raw = e.decode().unwrap_or_default();
                        quick_xml::escape::resolve_xml_entity(&raw)
                            .unwrap_or_default()
                            .to_string()
                    };
                    if !resolved.is_empty() && cur_tag == "title" {
                        title.push_str(&resolved);
                    }
                }
                Ok(XmlEvent::CData(ref e)) if in_entry => {
                    let txt = String::from_utf8_lossy(e.as_ref()).trim().to_string();
                    if !txt.is_empty() && cur_tag == "title" {
                        title.push_str(&txt);
                    }
                }
                Ok(XmlEvent::End(ref e)) => {
                    let name = String::from_utf8_lossy(e.name().as_ref())
                        .rsplit(':')
                        .next()
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if name == "item" || name == "entry" {
                        let candidate_url = if !enclosure_url.is_empty() {
                            &enclosure_url
                        } else {
                            &fallback_url
                        };
                        if !title.is_empty() && Self::is_safe_feed_url(candidate_url) {
                            entries.push(FeedEnclosureItem {
                                title: title.trim().to_string(),
                                media_url: candidate_url.trim().to_string(),
                                mime_type: mime_type.clone(),
                                byte_length,
                                guid: (!guid.is_empty()).then(|| guid.clone()),
                                published_at,
                            });
                        }
                        in_entry = false;
                        cur_tag.clear();
                    }
                }
                Ok(XmlEvent::Eof) | Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
        entries
    }

    /// Parse YouTube's public channel Atom XML (`feeds/videos.xml?channel_id=...`),
    /// extracting `<yt:videoId>`, `<title>`, `<link>`, `<published>`, `<media:thumbnail>`,
    /// `<media:description>`, and Shorts detection.
    pub fn parse_youtube_atom_xml(xml: &str) -> Vec<YouTubeAtomEntry> {
        let mut reader = Reader::from_str(xml);
        reader.config_mut().trim_text(true);
        let mut entries = Vec::new();
        let mut in_entry = false;
        let mut cur_tag = String::new();
        let mut video_id = String::new();
        let mut title = String::new();
        let mut url = String::new();
        let mut published_at: Option<DateTime<Utc>> = None;
        let mut thumbnail_url: Option<String> = None;
        let mut description = String::new();
        let mut buf = Vec::new();

        loop {
            match reader.read_event_into(&mut buf) {
                Ok(XmlEvent::Start(ref e)) => {
                    let raw_name = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                    let local = raw_name.rsplit(':').next().unwrap_or("").to_string();
                    if local == "entry" {
                        in_entry = true;
                        cur_tag.clear();
                        video_id.clear();
                        title.clear();
                        url.clear();
                        published_at = None;
                        thumbnail_url = None;
                        description.clear();
                    } else if in_entry {
                        cur_tag = raw_name.clone();
                        Self::capture_atom_attrs(&local, e, &mut url, &mut thumbnail_url);
                    }
                }
                Ok(XmlEvent::Empty(ref e)) if in_entry => {
                    let raw_name = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                    let local = raw_name.rsplit(':').next().unwrap_or("").to_string();
                    Self::capture_atom_attrs(&local, e, &mut url, &mut thumbnail_url);
                }
                Ok(XmlEvent::Text(ref e)) if in_entry => {
                    let txt = e
                        .decode()
                        .map(|c| c.into_owned())
                        .unwrap_or_else(|_| String::from_utf8_lossy(e.as_ref()).to_string());
                    let trimmed = txt.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let local = cur_tag.rsplit(':').next().unwrap_or("");
                    match (cur_tag.as_str(), local) {
                        ("yt:videoid", _) | (_, "videoid") => video_id.push_str(trimmed),
                        ("media:description", _) | (_, "description") => {
                            if !description.is_empty() {
                                description.push('\n');
                            }
                            description.push_str(trimmed);
                        }
                        (_, "title") => {
                            if !title.is_empty() && !title.ends_with(' ') {
                                title.push(' ');
                            }
                            title.push_str(trimmed);
                        }
                        (_, "published") => {
                            if published_at.is_none() {
                                published_at = DateTime::parse_from_rfc3339(trimmed)
                                    .ok()
                                    .map(|d| d.with_timezone(&Utc));
                            }
                        }
                        (_, "updated") if published_at.is_none() => {
                            published_at = DateTime::parse_from_rfc3339(trimmed)
                                .ok()
                                .map(|d| d.with_timezone(&Utc));
                        }
                        _ => {}
                    }
                }
                Ok(XmlEvent::GeneralRef(ref e)) if in_entry => {
                    let resolved = if let Ok(Some(ch)) = e.resolve_char_ref() {
                        ch.to_string()
                    } else {
                        let raw = e.decode().unwrap_or_default();
                        quick_xml::escape::resolve_xml_entity(&raw)
                            .unwrap_or_default()
                            .to_string()
                    };
                    if !resolved.is_empty() {
                        let local = cur_tag.rsplit(':').next().unwrap_or("");
                        match (cur_tag.as_str(), local) {
                            ("media:description", _) | (_, "description") => {
                                description.push_str(&resolved);
                            }
                            (_, "title") => {
                                if !title.is_empty() && !title.ends_with(' ') {
                                    title.push(' ');
                                }
                                title.push_str(&resolved);
                            }
                            _ => {}
                        }
                    }
                }
                Ok(XmlEvent::CData(ref e)) if in_entry => {
                    let txt = String::from_utf8_lossy(e.as_ref()).trim().to_string();
                    if !txt.is_empty() {
                        let local = cur_tag.rsplit(':').next().unwrap_or("");
                        match (cur_tag.as_str(), local) {
                            ("media:description", _) | (_, "description") => {
                                if !description.is_empty() {
                                    description.push('\n');
                                }
                                description.push_str(&txt);
                            }
                            (_, "title") => title.push_str(&txt),
                            _ => {}
                        }
                    }
                }
                Ok(XmlEvent::End(ref e)) => {
                    let local = String::from_utf8_lossy(e.name().as_ref())
                        .rsplit(':')
                        .next()
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if local == "entry" {
                        if !video_id.is_empty() && !title.is_empty() {
                            let final_url = if url.is_empty() {
                                format!("https://www.youtube.com/watch?v={video_id}")
                            } else {
                                url.clone()
                            };
                            let is_short = final_url.contains("/shorts/");
                            entries.push(YouTubeAtomEntry {
                                video_id: video_id.clone(),
                                title: title.clone(),
                                url: final_url,
                                published_at,
                                thumbnail_url: thumbnail_url.clone(),
                                description: if description.is_empty() {
                                    None
                                } else {
                                    Some(description.clone())
                                },
                                is_short,
                            });
                        }
                        in_entry = false;
                    }
                    cur_tag.clear();
                }
                Ok(XmlEvent::Eof) | Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
        entries
    }

    fn capture_atom_attrs(
        local: &str,
        e: &quick_xml::events::BytesStart<'_>,
        url: &mut String,
        thumbnail_url: &mut Option<String>,
    ) {
        if local == "link" {
            let mut rel_alt = false;
            let mut href = None;
            for attr in e.attributes().flatten() {
                let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                let v = String::from_utf8_lossy(&attr.value).to_string();
                if k == "rel" && v == "alternate" {
                    rel_alt = true;
                } else if k == "href" {
                    href = Some(v);
                }
            }
            if let Some(h) = href {
                if rel_alt || url.is_empty() {
                    *url = h;
                }
            }
        } else if local == "thumbnail" && thumbnail_url.is_none() {
            for attr in e.attributes().flatten() {
                let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                if k == "url" {
                    *thumbnail_url = Some(String::from_utf8_lossy(&attr.value).to_string());
                    break;
                }
            }
        }
    }

    pub fn prune_expired_entries(
        entries: Vec<ParsedFeedEntry>,
        retention_days: u32,
    ) -> Vec<ParsedFeedEntry> {
        let cutoff = Utc::now() - ChronoDuration::days(i64::from(retention_days.max(1)));
        entries
            .into_iter()
            .filter(|e| e.published_at.is_none_or(|dt| dt >= cutoff))
            .collect()
    }
}

impl ArrCatalogDomain for FeedsDomain {
    fn meta(&self) -> ArrModuleMeta {
        ArrEcosystemRegistry::all_metadata()
            .into_iter()
            .find(|m| m.id == ModuleId::MediaFeeds)
            .expect("feeds metadata registered")
    }

    fn build_search_queries(
        &self,
        _item: &CatalogItem,
        _node: Option<&CatalogNode>,
        _ids: &[ExternalIdRef],
    ) -> Vec<SearchQuery> {
        // Pinchflat / Podgrab ingest direct HTTP/RSS feeds rather than tracker indexers.
        Vec::new()
    }

    fn evaluate_candidate(
        &self,
        release_title: &str,
        profile: &str,
        _item: &CatalogItem,
    ) -> DomainScoreResult {
        let eff = if profile == "default" {
            "feeds-video"
        } else {
            profile
        };
        let eval = evaluate_release(release_title, &QualityProfile::preset(eff));
        DomainScoreResult {
            accepted: eval.accepted,
            total_score: eval.total_score,
            cutoff_met: eval.meets_cutoff,
            quality_label: eval.parsed.quality_label,
            reasons: eval.reject_reasons,
        }
    }

    fn plan_import_path(
        &self,
        item: &CatalogItem,
        node: Option<&CatalogNode>,
        source_path: &Path,
        _quality_label: &str,
    ) -> PathBuf {
        let channel = sanitize_path_segment(&item.title);
        let ep_title = node
            .map(|n| sanitize_path_segment(&n.title))
            .unwrap_or_else(|| channel.clone());
        let ext = source_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("mp4");
        item.root_path
            .join(channel)
            .join(format!("{ep_title}.{ext}"))
    }

    fn release_gate(&self, _item: &CatalogItem, _node: Option<&CatalogNode>) -> ReleaseGateStatus {
        ReleaseGateStatus::Available
    }
}

pub struct FeedsMediaModule {
    youtube: YouTubeEngine,
}

impl FeedsMediaModule {
    pub fn new(youtube: YouTubeEngine) -> Self {
        Self { youtube }
    }
}

#[async_trait]
impl Module for FeedsMediaModule {
    fn id(&self) -> ModuleId {
        ModuleId::MediaFeeds
    }

    fn display_name(&self) -> &'static str {
        "YouTube & Channel Feeds (yt-dlp / OAuth)"
    }

    fn description(&self) -> &'static str {
        "YouTube OAuth subscription sync, selectable channel RSS polling, and first-class yt-dlp acquisition"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        debug!("feeds/youtube module starting");
        self.youtube.run_loop(cancel).await
    }
}

fn is_disallowed_ipv4(ip: Ipv4Addr) -> bool {
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || ip.octets()[0] == 100 && (ip.octets()[1] & 0b1100_0000) == 64
}

fn is_disallowed_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_disallowed_ipv4(v4);
    }
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (ip.segments()[0] & 0xfe00) == 0xfc00
        || (ip.segments()[0] & 0xffc0) == 0xfe80
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rss_enclosures_and_atom_rel_enclosure_with_metadata() {
        let rss = r#"<?xml version="1.0" encoding="utf-8"?>
        <rss version="2.0">
          <channel>
            <item>
              <title><![CDATA[Episode 42: Rust &amp; Tokio]]></title>
              <guid>ep-42</guid>
              <pubDate>Mon, 01 Dec 2025 12:00:00 +0000</pubDate>
              <link>https://feeds.example.org/show/ep42</link>
              <enclosure url="https://cdn.example.org/audio/ep42.mp3" length="52428800" type="audio/mpeg" />
            </item>
          </channel>
        </rss>"#;

        let detailed = FeedsDomain::parse_feed_items_detailed(rss);
        assert_eq!(detailed.len(), 1);
        assert_eq!(detailed[0].title, "Episode 42: Rust &amp; Tokio");
        assert_eq!(
            detailed[0].media_url,
            "https://cdn.example.org/audio/ep42.mp3"
        );
        assert_eq!(detailed[0].mime_type.as_deref(), Some("audio/mpeg"));
        assert_eq!(detailed[0].byte_length, Some(52_428_800));
        assert_eq!(detailed[0].guid.as_deref(), Some("ep-42"));
        assert!(detailed[0].published_at.is_some());

        let atom = r#"<?xml version="1.0" encoding="utf-8"?>
        <feed xmlns="http://www.w3.org/2005/Atom">
          <entry>
            <id>urn:uuid:abc-123</id>
            <title>Atom Audio &amp; Video Drop</title>
            <published>2025-12-02T08:30:00Z</published>
            <link rel="alternate" href="https://example.org/post/1" />
            <link rel="enclosure" href="https://cdn.example.org/video/drop.mp4" type="video/mp4" length="999000" />
          </entry>
        </feed>"#;

        let atom_items = FeedsDomain::parse_feed_items_detailed(atom);
        assert_eq!(atom_items.len(), 1);
        assert_eq!(atom_items[0].title, "Atom Audio & Video Drop");
        assert_eq!(
            atom_items[0].media_url,
            "https://cdn.example.org/video/drop.mp4"
        );
        assert_eq!(atom_items[0].mime_type.as_deref(), Some("video/mp4"));
        assert_eq!(atom_items[0].byte_length, Some(999_000));
        assert_eq!(atom_items[0].guid.as_deref(), Some("urn:uuid:abc-123"));
    }

    #[test]
    fn validates_safe_feed_links_and_drops_unsafe_entries() {
        assert!(FeedsDomain::is_safe_feed_url("https://cdn.example.org/ep.mp3"));
        assert!(FeedsDomain::is_safe_feed_url("http://feeds.example.org/rss"));

        assert!(!FeedsDomain::is_safe_feed_url("javascript:alert(1)"));
        assert!(!FeedsDomain::is_safe_feed_url("file:///etc/passwd"));
        assert!(!FeedsDomain::is_safe_feed_url("data:text/plain,hello"));
        assert!(!FeedsDomain::is_safe_feed_url("https://user:pass@example.org/a.mp3"));
        assert!(!FeedsDomain::is_safe_feed_url("http://127.0.0.1:8080/a.mp3"));
        assert!(!FeedsDomain::is_safe_feed_url("http://169.254.169.254/latest/meta-data"));
        assert!(!FeedsDomain::is_safe_feed_url("http://192.168.1.5/media.mp4"));
        assert!(!FeedsDomain::is_safe_feed_url("http://localhost/feed"));

        let mixed_rss = r#"<rss version="2.0"><channel>
          <item>
            <title>Unsafe XSS</title>
            <enclosure url="javascript:alert(1)" type="audio/mpeg" length="10" />
          </item>
          <item>
            <title>Unsafe SSRF</title>
            <enclosure url="http://169.254.169.254/secret.mp3" type="audio/mpeg" length="10" />
          </item>
          <item>
            <title>Safe Item</title>
            <enclosure url="https://cdn.example.org/safe.mp3" type="audio/mpeg" length="1024" />
          </item>
        </channel></rss>"#;

        let parsed = FeedsDomain::parse_feed_xml(mixed_rss);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].title, "Safe Item");
        assert_eq!(parsed[0].media_url, "https://cdn.example.org/safe.mp3");
    }

    #[test]
    fn prune_expired_entries_retains_recent_and_undated() {
        let recent = ParsedFeedEntry {
            title: "Recent".into(),
            media_url: "https://cdn.example.org/1.mp3".into(),
            published_at: Some(Utc::now() - ChronoDuration::days(2)),
        };
        let old = ParsedFeedEntry {
            title: "Old".into(),
            media_url: "https://cdn.example.org/2.mp3".into(),
            published_at: Some(Utc::now() - ChronoDuration::days(40)),
        };
        let undated = ParsedFeedEntry {
            title: "Undated".into(),
            media_url: "https://cdn.example.org/3.mp3".into(),
            published_at: None,
        };
        let kept = FeedsDomain::prune_expired_entries(vec![recent, old, undated], 14);
        assert_eq!(kept.len(), 2);
        assert_eq!(kept[0].title, "Recent");
        assert_eq!(kept[1].title, "Undated");
    }
}
