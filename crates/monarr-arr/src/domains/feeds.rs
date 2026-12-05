use crate::domains::youtube::{
    presets, remove_file_if_within_root, validate_http_url, YouTubeEngine,
};
use crate::{sanitize_path_segment, ArrEcosystemRegistry};
use async_trait::async_trait;
use chrono::{DateTime, Datelike, Duration as ChronoDuration, Utc};
use monarr_core::config::FeedsDomainConfig;
use monarr_core::{
    ArrCatalogDomain, ArrModuleMeta, CatalogItem, CatalogNode, DomainScoreResult, EventBus,
    ExternalIdRef, MediaKind, Module, ModuleId, MonarrError, MonarrEvent, PostProcessJobKind,
    ReleaseGateStatus, Result, SearchQuery,
};
use monarr_db::youtube::{
    NewRssFeedInput, NewRssFeedItemInput, RssFeedItemRow, RssFeedPatch, RssFeedRow,
};
use monarr_db::{Database, MediaFileEntry, PostprocessJobRow};
use monarr_kernel::{AdmissionKind, ContainerMemoryBudget, SharedAdmissionController};
use monarr_scoring::{evaluate_release, QualityProfile};
use quick_xml::events::Event as XmlEvent;
use quick_xml::Reader;
use reqwest::header::{ETAG, IF_MODIFIED_SINCE, IF_NONE_MATCH, LAST_MODIFIED};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Notify, RwLock, Semaphore};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use url::{Host, Url};
use uuid::Uuid;

const MAX_RSS_BODY_BYTES: usize = 2 * 1024 * 1024;
const RSS_DOWNLOAD_CHUNK_BYTES: usize = 64 * 1024;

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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedFeedMetadata {
    pub title: Option<String>,
    pub description: Option<String>,
    pub artwork_url: Option<String>,
    pub items: Vec<FeedEnclosureItem>,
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
        Self::parse_feed_items_inner(xml, false)
    }

    /// Parse channel-level metadata (`title`, `description`, `itunes:image` / `image/url`)
    /// alongside safe enclosure items.
    pub fn parse_feed_with_metadata(xml: &str) -> ParsedFeedMetadata {
        Self::parse_feed_with_metadata_inner(xml, false)
    }

    fn parse_feed_with_metadata_inner(xml: &str, allow_loopback_test: bool) -> ParsedFeedMetadata {
        let mut reader = Reader::from_str(xml);
        reader.config_mut().trim_text(true);
        let mut meta = ParsedFeedMetadata::default();
        let mut in_entry = false;
        let mut in_channel_image = false;
        let mut cur_tag = String::new();
        let mut title = String::new();
        let mut desc = String::new();
        let mut buf = Vec::new();

        loop {
            match reader.read_event_into(&mut buf) {
                Ok(XmlEvent::Start(ref e)) => {
                    let raw = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                    let local = raw.rsplit(':').next().unwrap_or("").to_string();
                    if local == "item" || local == "entry" {
                        in_entry = true;
                    } else if !in_entry {
                        if local == "image" {
                            if let Some(href) = attr_value(e, "href") {
                                if meta.artwork_url.is_none()
                                    && (Self::is_safe_feed_url(&href) || allow_loopback_test)
                                {
                                    meta.artwork_url = Some(href);
                                }
                            } else {
                                in_channel_image = true;
                            }
                        }
                        cur_tag = raw;
                    }
                }
                Ok(XmlEvent::Empty(ref e)) if !in_entry => {
                    let raw = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                    let local = raw.rsplit(':').next().unwrap_or("");
                    if local == "image" || raw == "itunes:image" {
                        if let Some(href) = attr_value(e, "href") {
                            if meta.artwork_url.is_none()
                                && (Self::is_safe_feed_url(&href) || allow_loopback_test)
                            {
                                meta.artwork_url = Some(href);
                            }
                        }
                    }
                }
                Ok(XmlEvent::Text(ref e)) if !in_entry => {
                    let txt = e
                        .decode()
                        .map(|c| c.into_owned())
                        .unwrap_or_else(|_| String::from_utf8_lossy(e.as_ref()).to_string());
                    let trimmed = txt.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let local = cur_tag.rsplit(':').next().unwrap_or("");
                    if in_channel_image && local == "url" {
                        if meta.artwork_url.is_none()
                            && (Self::is_safe_feed_url(trimmed) || allow_loopback_test)
                        {
                            meta.artwork_url = Some(trimmed.to_string());
                        }
                    } else if !in_channel_image {
                        match local {
                            "title" if meta.title.is_none() => title.push_str(trimmed),
                            "description" | "subtitle" | "summary"
                                if meta.description.is_none() =>
                            {
                                desc.push_str(trimmed);
                            }
                            _ => {}
                        }
                    }
                }
                Ok(XmlEvent::CData(ref e)) if !in_entry => {
                    let txt = String::from_utf8_lossy(e.as_ref()).trim().to_string();
                    if !txt.is_empty() && !in_channel_image {
                        let local = cur_tag.rsplit(':').next().unwrap_or("");
                        match local {
                            "title" if meta.title.is_none() => title.push_str(&txt),
                            "description" | "subtitle" | "summary"
                                if meta.description.is_none() =>
                            {
                                desc.push_str(&txt);
                            }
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
                    if local == "item" || local == "entry" {
                        in_entry = false;
                    } else if local == "image" {
                        in_channel_image = false;
                    } else if !in_entry {
                        if local == "title" && meta.title.is_none() && !title.trim().is_empty() {
                            meta.title = Some(title.trim().to_string());
                        } else if matches!(local.as_str(), "description" | "subtitle" | "summary")
                            && meta.description.is_none()
                            && !desc.trim().is_empty()
                        {
                            meta.description = Some(desc.trim().to_string());
                        }
                    }
                    cur_tag.clear();
                }
                Ok(XmlEvent::Eof) | Err(_) => break,
                _ => {}
            }
            buf.clear();
        }
        meta.items = Self::parse_feed_items_inner(xml, allow_loopback_test);
        meta
    }

    fn parse_feed_items_inner(xml: &str, allow_loopback_test: bool) -> Vec<FeedEnclosureItem> {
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

        let capture_media_attrs =
            |name: &str,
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
                        } else if (rel.is_empty() || rel == "alternate") && fallback_url.is_empty()
                        {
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
                        let url_ok = Self::is_safe_feed_url(candidate_url)
                            || (cfg!(test) && allow_loopback_test);
                        if !title.is_empty() && url_ok {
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

fn attr_value(e: &quick_xml::events::BytesStart<'_>, attr_name: &str) -> Option<String> {
    for attr in e.attributes().flatten() {
        let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
        if k == attr_name {
            let v = attr
                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .map(|c| c.into_owned())
                .unwrap_or_else(|_| String::from_utf8_lossy(&attr.value).to_string());
            if !v.trim().is_empty() {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct AddRssFeedReq {
    #[serde(alias = "url")]
    pub feed_url: String,
    pub title: Option<String>,
    pub feed_kind: Option<String>,
    pub enabled: Option<bool>,
    pub preset_id: Option<String>,
    pub output_root: Option<String>,
    pub folder_template: Option<String>,
    pub filename_template: Option<String>,
    pub retention_days: Option<u32>,
    pub max_items_keep: Option<u32>,
    pub download_after: Option<DateTime<Utc>>,
    pub poll_interval_secs: Option<u64>,
    pub dry_run: bool,
}

#[derive(Clone)]
pub struct RssFeedEngine {
    cfg: Arc<RwLock<FeedsDomainConfig>>,
    db: Database,
    events: EventBus,
    admission: SharedAdmissionController,
    http: reqwest::Client,
    dl_sem: Arc<Semaphore>,
    queue_notify: Arc<Notify>,
    #[cfg(test)]
    test_allow_loopback: bool,
}

impl RssFeedEngine {
    pub fn new(cfg: FeedsDomainConfig, db: Database, events: EventBus) -> Self {
        let budget = ContainerMemoryBudget::detect();
        let admission = SharedAdmissionController::new(&budget);
        Self::with_shared(Arc::new(RwLock::new(cfg)), db, events, admission)
    }

    pub fn from_youtube(youtube: &YouTubeEngine) -> Self {
        Self::with_shared(
            Arc::clone(youtube.cfg()),
            youtube.db().clone(),
            youtube.events().clone(),
            youtube.admission().clone(),
        )
    }

    pub fn with_shared(
        cfg: Arc<RwLock<FeedsDomainConfig>>,
        db: Database,
        events: EventBus,
        admission: SharedAdmissionController,
    ) -> Self {
        let redirect_policy = reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.error("too many redirects");
            }
            if let Err(reason) = FeedsDomain::validate_safe_feed_url(attempt.url().as_str()) {
                return attempt.error(format!("SSRF blocked redirect: {reason}"));
            }
            attempt.follow()
        });
        let http = reqwest::Client::builder()
            .no_proxy()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(30))
            .redirect(redirect_policy)
            .user_agent("Monarr/0.1 (+https://github.com/monarr/monarr)")
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        Self {
            cfg,
            db,
            events,
            admission,
            http,
            dl_sem: Arc::new(Semaphore::new(1)),
            queue_notify: Arc::new(Notify::new()),
            #[cfg(test)]
            test_allow_loopback: false,
        }
    }

    #[cfg(test)]
    pub fn with_test_allow_loopback(mut self, allow: bool) -> Self {
        self.test_allow_loopback = allow;
        if allow {
            self.http = reqwest::Client::builder()
                .no_proxy()
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(15))
                .redirect(reqwest::redirect::Policy::custom(|attempt| {
                    if attempt.previous().len() >= 5 {
                        return attempt.error("too many redirects");
                    }
                    if let Err(reason) = FeedsDomain::validate_safe_feed_url(attempt.url().as_str())
                    {
                        return attempt.error(format!("SSRF blocked redirect: {reason}"));
                    }
                    attempt.follow()
                }))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new());
        }
        self
    }

    fn allow_loopback_in_tests(&self) -> bool {
        #[cfg(test)]
        {
            self.test_allow_loopback
        }
        #[cfg(not(test))]
        {
            false
        }
    }

    async fn validate_url_and_resolved_ips(&self, raw: &str) -> Result<Url> {
        if self.allow_loopback_in_tests() {
            return validate_http_url(raw);
        }
        let parsed = FeedsDomain::validate_safe_feed_url(raw)
            .map_err(|e| MonarrError::Policy(format!("unsafe feed URL: {e}")))?;
        if let Some(host) = parsed.host_str() {
            let port = parsed.port_or_known_default().unwrap_or(443);
            if let Ok(addrs) = tokio::net::lookup_host((host, port)).await {
                for addr in addrs {
                    match addr.ip() {
                        IpAddr::V4(v4) if is_disallowed_ipv4(v4) => {
                            return Err(MonarrError::Policy(format!(
                                "feed host '{host}' resolved to disallowed IPv4 {v4}"
                            )));
                        }
                        IpAddr::V6(v6) if is_disallowed_ipv6(v6) => {
                            return Err(MonarrError::Policy(format!(
                                "feed host '{host}' resolved to disallowed IPv6 {v6}"
                            )));
                        }
                        _ => {}
                    }
                }
            }
        }
        Ok(parsed)
    }

    pub async fn run_loop(&self, cancel: CancellationToken) -> Result<()> {
        if let Ok(reset) = self.db.reset_stale_downloading_rss_items().await {
            if reset > 0 {
                info!(reset, "re-queued interrupted RSS downloads from prior run");
            }
        }
        let poll_secs = self.cfg.read().await.rss_poll_interval_secs.max(60);
        let mut poll_tick = tokio::time::interval(Duration::from_secs(poll_secs));
        let mut queue_tick = tokio::time::interval(Duration::from_secs(30));
        let mut retention_tick = tokio::time::interval(Duration::from_secs(6 * 3600));
        poll_tick.tick().await;
        retention_tick.tick().await;

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    debug!("rss feed engine cancelled");
                    break;
                }
                _ = self.queue_notify.notified() => {
                    let _ = self.process_queue_batch(8).await;
                }
                _ = queue_tick.tick() => {
                    let _ = self.process_queue_batch(4).await;
                }
                _ = poll_tick.tick() => {
                    if let Err(e) = self.poll_enabled_feeds().await {
                        warn!(error = %e, "scheduled rss feed poll failed");
                    }
                }
                _ = retention_tick.tick() => {
                    if let Err(e) = self.apply_retention().await {
                        warn!(error = %e, "rss retention pass failed");
                    }
                }
            }
        }
        Ok(())
    }

    pub async fn add_feed(&self, req: AddRssFeedReq) -> Result<Value> {
        let cfg = self.cfg.read().await.clone();
        self.validate_url_and_resolved_ips(&req.feed_url).await?;
        if let Some(ref root) = req.output_root {
            presets::validate_output_root(&cfg, Path::new(root), &[])?;
        }
        if let Some(ref tpl) = req.folder_template {
            presets::validate_template_string(tpl)?;
        }
        if let Some(ref tpl) = req.filename_template {
            presets::validate_template_string(tpl)?;
        }

        let fetched = self.fetch_feed_xml(&req.feed_url, None, None).await?;
        let meta = match fetched {
            RssFetchOutcome::Fetched { body, .. } => {
                FeedsDomain::parse_feed_with_metadata_inner(&body, self.allow_loopback_in_tests())
            }
            RssFetchOutcome::NotModified => ParsedFeedMetadata::default(),
        };

        let resolved_title = req
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or(meta.title.clone())
            .unwrap_or_else(|| req.feed_url.clone());

        if req.dry_run {
            return Ok(json!({
                "dry_run": true,
                "title": resolved_title,
                "description": meta.description,
                "artwork_url": meta.artwork_url,
                "items_found": meta.items.len(),
                "items_preview": meta.items.iter().take(20).collect::<Vec<_>>(),
            }));
        }

        let feed_id = format!(
            "rss-{}",
            &hex::encode(Sha256::digest(req.feed_url.trim().as_bytes()))[..16]
        );
        let feed = self
            .db
            .upsert_rss_feed(&NewRssFeedInput {
                id: feed_id,
                title: resolved_title,
                feed_url: req.feed_url.trim().to_string(),
                feed_kind: req.feed_kind.unwrap_or_else(|| "podcast".to_string()),
                enabled: req.enabled.unwrap_or(true),
                preset_id: req.preset_id,
                output_root: req.output_root,
                folder_template: req.folder_template,
                filename_template: req.filename_template,
                artwork_url: meta.artwork_url,
                description: meta.description,
                retention_days: req.retention_days,
                max_items_keep: req.max_items_keep,
                download_after: req.download_after,
                poll_interval_secs: req.poll_interval_secs.unwrap_or(cfg.rss_poll_interval_secs),
            })
            .await?;

        let poll_summary = if feed.enabled {
            self.poll_feed(&feed.id, false).await.unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        let fresh = self.db.get_rss_feed(&feed.id).await?.unwrap_or(feed);
        Ok(json!({ "feed": fresh, "poll": poll_summary }))
    }

    pub async fn list_feeds(
        &self,
        enabled: Option<bool>,
        limit: usize,
        offset: usize,
    ) -> Result<Value> {
        let (items, total) = self.db.list_rss_feeds(enabled, limit, offset).await?;
        Ok(json!({ "total": total, "count": items.len(), "items": items }))
    }

    pub async fn update_feed(&self, id: &str, patch: RssFeedPatch) -> Result<RssFeedRow> {
        let cfg = self.cfg.read().await.clone();
        if let Some(Some(ref root)) = patch.output_root {
            presets::validate_output_root(&cfg, Path::new(root), &[])?;
        }
        if let Some(Some(ref tpl)) = patch.folder_template {
            presets::validate_template_string(tpl)?;
        }
        if let Some(Some(ref tpl)) = patch.filename_template {
            presets::validate_template_string(tpl)?;
        }
        self.db
            .update_rss_feed(id, patch)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("rss feed '{id}' not found")))
    }

    pub async fn delete_feed(&self, id: &str) -> Result<Value> {
        let deleted = self.db.delete_rss_feed(id).await?;
        if !deleted {
            return Err(MonarrError::NotFound(format!("rss feed '{id}' not found")));
        }
        Ok(json!({ "deleted": true, "id": id }))
    }

    pub async fn list_items(
        &self,
        feed_id: Option<&str>,
        status: Option<&str>,
        limit: usize,
        offset: usize,
    ) -> Result<Value> {
        let (items, total) = self
            .db
            .list_rss_feed_items(feed_id, status, limit, offset)
            .await?;
        Ok(json!({ "total": total, "count": items.len(), "items": items }))
    }

    pub async fn item_action(&self, item_id: &str, action: &str) -> Result<Value> {
        let item = self
            .db
            .get_rss_feed_item(item_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("rss item '{item_id}' not found")))?;
        match action.trim().to_ascii_lowercase().as_str() {
            "download" | "retry" | "queue" => {
                self.db.set_rss_item_status(item_id, "queued", None).await?;
                self.queue_notify.notify_one();
            }
            "skip" => {
                self.db
                    .set_rss_item_status(item_id, "skipped", Some("manual_skip"))
                    .await?;
            }
            "delete_file" => {
                if let Some(ref fp) = item.file_path {
                    let cfg = self.cfg.read().await.clone();
                    let feed = self.db.get_rss_feed(&item.feed_id).await?;
                    let root = self.effective_feed_root(&cfg, feed.as_ref()).await;
                    remove_file_if_within_root(&root, Path::new(fp)).await?;
                }
                if let Some(ref mf_id) = item.media_file_id {
                    let _ = self.db.delete_media_file_by_id(mf_id).await;
                }
                self.db
                    .set_rss_item_status(item_id, "deleted", Some("manual_delete"))
                    .await?;
            }
            other => {
                return Err(MonarrError::Config(format!(
                    "unsupported rss item action '{other}'"
                )));
            }
        }
        let updated = self.db.get_rss_feed_item(item_id).await?;
        Ok(json!({ "ok": true, "item": updated }))
    }

    pub async fn poll_enabled_feeds(&self) -> Result<Value> {
        let (feeds, _) = self.db.list_rss_feeds(Some(true), 500, 0).await?;
        let mut polled = 0usize;
        let mut queued_total = 0usize;
        let mut errors = Vec::new();
        for feed in feeds {
            match self.poll_feed(&feed.id, false).await {
                Ok(res) => {
                    polled += 1;
                    queued_total += res.get("queued").and_then(Value::as_u64).unwrap_or(0) as usize;
                }
                Err(e) => {
                    errors.push(json!({ "feed_id": feed.id, "error": e.to_string() }));
                }
            }
        }
        if queued_total > 0 {
            self.queue_notify.notify_one();
        }
        Ok(json!({
            "feeds_polled": polled,
            "items_queued": queued_total,
            "errors": errors,
        }))
    }

    pub async fn poll_feed(&self, feed_id: &str, dry_run: bool) -> Result<Value> {
        let feed = self
            .db
            .get_rss_feed(feed_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("rss feed '{feed_id}' not found")))?;

        let fetched = match self
            .fetch_feed_xml(
                &feed.feed_url,
                feed.etag.as_deref(),
                feed.last_modified.as_deref(),
            )
            .await
        {
            Ok(f) => f,
            Err(e) => {
                if !dry_run {
                    let _ = self
                        .db
                        .mark_rss_feed_polled(&feed.id, None, None, Some(&e.to_string()))
                        .await;
                }
                return Err(e);
            }
        };

        let (body, etag, last_modified) = match fetched {
            RssFetchOutcome::NotModified => {
                if !dry_run {
                    self.db
                        .mark_rss_feed_polled(&feed.id, None, None, None)
                        .await?;
                }
                return Ok(json!({
                    "feed_id": feed.id,
                    "not_modified": true,
                    "entries_seen": 0,
                    "queued": 0,
                }));
            }
            RssFetchOutcome::Fetched {
                body,
                etag,
                last_modified,
            } => (body, etag, last_modified),
        };

        let meta =
            FeedsDomain::parse_feed_with_metadata_inner(&body, self.allow_loopback_in_tests());
        let mut items = meta.items;
        if let Some(max_keep) = feed.max_items_keep {
            items.truncate(max_keep.max(1) as usize);
        }

        if dry_run {
            return Ok(json!({
                "feed_id": feed.id,
                "dry_run": true,
                "entries_seen": items.len(),
                "items": items,
            }));
        }

        let mut discovered_new = 0usize;
        let mut queued = 0usize;
        let mut skipped = 0usize;
        for item in &items {
            let guid = item.guid.clone().unwrap_or_else(|| item.media_url.clone());
            let before_cutoff = match (feed.download_after, item.published_at) {
                (Some(cut), Some(pub_dt)) => pub_dt < cut,
                _ => false,
            };
            let (status, skip_reason) = if !feed.enabled {
                ("discovered", None)
            } else if before_cutoff {
                ("skipped", Some("before_cutoff"))
            } else {
                ("queued", None)
            };
            let item_id = format!(
                "rssi-{}",
                &hex::encode(Sha256::digest(format!("{}:{guid}", feed.id).as_bytes()))[..16]
            );
            let inserted = self
                .db
                .upsert_rss_feed_item_discovered(&NewRssFeedItemInput {
                    id: item_id,
                    feed_id: feed.id.clone(),
                    item_guid: guid,
                    title: item.title.clone(),
                    media_url: item.media_url.clone(),
                    mime_type: item.mime_type.clone(),
                    expected_bytes: item.byte_length,
                    published_at: item.published_at,
                    status: status.to_string(),
                    skip_reason: skip_reason.map(str::to_string),
                })
                .await?;
            if inserted {
                discovered_new += 1;
                if status == "queued" {
                    queued += 1;
                } else if status == "skipped" {
                    skipped += 1;
                }
            }
        }

        self.db
            .mark_rss_feed_polled(&feed.id, etag.as_deref(), last_modified.as_deref(), None)
            .await?;

        if queued > 0 {
            self.queue_notify.notify_one();
        }
        Ok(json!({
            "feed_id": feed.id,
            "entries_seen": items.len(),
            "discovered_new": discovered_new,
            "queued": queued,
            "skipped": skipped,
        }))
    }

    async fn fetch_feed_xml(
        &self,
        url: &str,
        etag: Option<&str>,
        last_modified: Option<&str>,
    ) -> Result<RssFetchOutcome> {
        self.validate_url_and_resolved_ips(url).await?;
        let mut req = self.http.get(url);
        if let Some(e) = etag {
            req = req.header(IF_NONE_MATCH, e);
        }
        if let Some(lm) = last_modified {
            req = req.header(IF_MODIFIED_SINCE, lm);
        }
        let resp = req
            .send()
            .await
            .map_err(|e| MonarrError::Network(format!("rss fetch failed: {e}")))?;
        let status = resp.status();
        if status == reqwest::StatusCode::NOT_MODIFIED {
            return Ok(RssFetchOutcome::NotModified);
        }
        if !status.is_success() {
            return Err(MonarrError::Network(format!(
                "rss feed returned HTTP {status}"
            )));
        }
        let next_etag = resp
            .headers()
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let next_lm = resp
            .headers()
            .get(LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| MonarrError::Network(format!("rss body read failed: {e}")))?;
        let slice = &bytes[..bytes.len().min(MAX_RSS_BODY_BYTES)];
        Ok(RssFetchOutcome::Fetched {
            body: String::from_utf8_lossy(slice).into_owned(),
            etag: next_etag,
            last_modified: next_lm,
        })
    }

    pub async fn process_queue_batch(&self, max_items: usize) -> Result<Value> {
        let mut processed = 0usize;
        let mut succeeded = 0usize;
        let mut failed = 0usize;

        for _ in 0..max_items.max(1) {
            let permit = match self.dl_sem.clone().try_acquire_owned() {
                Ok(p) => p,
                Err(_) => break,
            };
            let Some(item) = self.db.claim_next_queued_rss_item().await? else {
                drop(permit);
                break;
            };
            processed += 1;
            let res = self.download_single_item(&item).await;
            drop(permit);
            match res {
                Ok(()) => succeeded += 1,
                Err(e) => {
                    failed += 1;
                    warn!(item_id = %item.id, error = %e, "rss enclosure download failed");
                    let _ = self.db.mark_rss_item_failed(&item.id, &e.to_string()).await;
                }
            }
        }
        Ok(json!({
            "processed": processed,
            "succeeded": succeeded,
            "failed": failed,
        }))
    }

    async fn effective_feed_root(
        &self,
        cfg: &FeedsDomainConfig,
        feed: Option<&RssFeedRow>,
    ) -> PathBuf {
        if let Some(f) = feed {
            if let Some(ref r) = f.output_root {
                if !r.trim().is_empty() {
                    return PathBuf::from(r.trim());
                }
            }
            if let Some(ref pid) = f.preset_id {
                if let Ok(chain) = self.db.resolve_preset_chain(pid).await {
                    let spec = presets::ResolvedDownloadSpec::resolve(cfg, &chain, None);
                    return spec.output_root;
                }
            }
        }
        cfg.root_path.clone()
    }

    async fn download_single_item(&self, item: &RssFeedItemRow) -> Result<()> {
        self.validate_url_and_resolved_ips(&item.media_url).await?;
        let cfg = self.cfg.read().await.clone();
        let feed = self.db.get_rss_feed(&item.feed_id).await?;
        let root = self.effective_feed_root(&cfg, feed.as_ref()).await;
        presets::validate_output_root(&cfg, &root, &[])?;

        let staging_dir = root.join(".staging");
        tokio::fs::create_dir_all(&staging_dir)
            .await
            .map_err(|e| MonarrError::Storage(format!("failed creating rss staging dir: {e}")))?;
        let part_path = staging_dir.join(format!("rss-{}.part", sanitize_path_segment(&item.id)));

        let mut resp = self
            .http
            .get(&item.media_url)
            .send()
            .await
            .map_err(|e| MonarrError::Network(format!("rss enclosure GET failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "rss enclosure returned HTTP {}",
                resp.status()
            )));
        }
        let total_bytes = resp.content_length().or(item.expected_bytes);
        if let Some(expected) = total_bytes {
            if expected > cfg.rss_max_enclosure_bytes {
                return Err(MonarrError::Policy(format!(
                    "rss enclosure size {} exceeds max cap {}",
                    expected, cfg.rss_max_enclosure_bytes
                )));
            }
        }

        self.events.publish(MonarrEvent::FeedDownloadProgress {
            source_kind: "rss".into(),
            item_id: item.id.clone(),
            channel_id: Some(item.feed_id.clone()),
            title: item.title.clone(),
            stage: "downloading".into(),
            percent: Some(0.0),
            downloaded_bytes: 0,
            total_bytes,
            speed_bps: None,
            eta_secs: None,
            at: Utc::now(),
        });

        let mut file = tokio::fs::File::create(&part_path)
            .await
            .map_err(|e| MonarrError::Storage(format!("failed creating part file: {e}")))?;
        let mut downloaded = 0u64;
        let started = Instant::now();
        let mut last_emit = Instant::now() - Duration::from_secs(2);

        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| MonarrError::Network(format!("rss enclosure stream error: {e}")))?
        {
            downloaded += chunk.len() as u64;
            if downloaded > cfg.rss_max_enclosure_bytes {
                drop(file);
                let _ = tokio::fs::remove_file(&part_path).await;
                return Err(MonarrError::Policy(format!(
                    "rss enclosure exceeded max size ({downloaded} > {})",
                    cfg.rss_max_enclosure_bytes
                )));
            }
            for sub in chunk.chunks(RSS_DOWNLOAD_CHUNK_BYTES) {
                file.write_all(sub)
                    .await
                    .map_err(|e| MonarrError::Storage(format!("failed writing rss chunk: {e}")))?;
            }
            if last_emit.elapsed() >= Duration::from_secs(1) {
                last_emit = Instant::now();
                let elapsed = started.elapsed().as_secs_f64().max(0.1);
                let speed = (downloaded as f64 / elapsed).round() as u64;
                let pct = total_bytes
                    .filter(|t| *t > 0)
                    .map(|t| ((downloaded as f64 / t as f64) * 100.0).clamp(0.0, 100.0) as f32);
                self.events.publish(MonarrEvent::FeedDownloadProgress {
                    source_kind: "rss".into(),
                    item_id: item.id.clone(),
                    channel_id: Some(item.feed_id.clone()),
                    title: item.title.clone(),
                    stage: "downloading".into(),
                    percent: pct,
                    downloaded_bytes: downloaded,
                    total_bytes,
                    speed_bps: Some(speed),
                    eta_secs: total_bytes.and_then(|t| {
                        (speed > 0 && t > downloaded).then_some((t - downloaded) / speed)
                    }),
                    at: Utc::now(),
                });
            }
        }
        file.flush()
            .await
            .map_err(|e| MonarrError::Storage(e.to_string()))?;
        drop(file);

        let ext = infer_enclosure_ext(&item.media_url, item.mime_type.as_deref());
        let feed_title = feed
            .as_ref()
            .map(|f| f.title.clone())
            .or_else(|| item.feed_title.clone())
            .unwrap_or_else(|| item.feed_id.clone());
        let pub_dt = item.published_at.unwrap_or_else(Utc::now);
        let folder_tpl = feed
            .as_ref()
            .and_then(|f| f.folder_template.clone())
            .unwrap_or_else(|| "{channel}".to_string());
        let file_tpl = feed
            .as_ref()
            .and_then(|f| f.filename_template.clone())
            .unwrap_or_else(|| "{year}-{month_padded}-{day_padded} - {file_title}".to_string());
        let ctx = presets::TemplateContext {
            subscription_name: feed_title.clone(),
            uploader: feed_title.clone(),
            title: item.title.clone(),
            uid: item.id.clone(),
            ext: ext.clone(),
            published_at: pub_dt,
            season: pub_dt.year(),
            episode: (pub_dt.month() * 100 + pub_dt.day()) as i32,
            episode_numbering_mode: "date_mmdd".into(),
            playlist_index: None,
            playlist_title: None,
        };
        let mut spec = presets::ResolvedDownloadSpec::resolve(&cfg, &[], None);
        spec.output_root = root.clone();
        spec.folder_template = folder_tpl;
        spec.season_folder_template = String::new();
        spec.filename_template = file_tpl;
        let dest_path = presets::render_output_path(&spec, &ctx)?;
        if let Some(parent) = dest_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| MonarrError::Storage(e.to_string()))?;
        }
        match tokio::fs::rename(&part_path, &dest_path).await {
            Ok(()) => {}
            Err(_) => {
                tokio::fs::copy(&part_path, &dest_path)
                    .await
                    .map_err(|e| MonarrError::Storage(e.to_string()))?;
                let _ = tokio::fs::remove_file(&part_path).await;
            }
        }

        let catalog_item_id = self
            .ensure_catalog_item_for_feed(&root, feed.as_ref(), &feed_title, &item.feed_id)
            .await?;
        let media_file_id = Uuid::new_v4().to_string();
        let (dev, ino) = stat_dev_ino_rss(&dest_path);
        self.db
            .insert_media_file(&MediaFileEntry {
                id: media_file_id.clone(),
                catalog_item_id: catalog_item_id.clone(),
                path: dest_path.clone(),
                size_bytes: downloaded,
                dev,
                ino,
                quality_label: "rss".to_string(),
                score: 100,
                source_info_hash: None,
                imported_at: Utc::now(),
            })
            .await?;

        let _medium_permit = self.admission.acquire(AdmissionKind::DiskProbe).await.ok();
        let now = Utc::now();
        let mut jobs = vec![PostprocessJobRow {
            id: Uuid::new_v4().to_string(),
            module_id: "media_feeds".to_string(),
            catalog_item_id: catalog_item_id.clone(),
            media_file_id: Some(media_file_id.clone()),
            job_kind: PostProcessJobKind::FeedMediainfoProbe.as_str().to_string(),
            status: "queued".to_string(),
            inode_lock_checked: true,
            dry_run: false,
            detail_json: json!({ "path": dest_path.to_string_lossy() }),
            created_at: now,
            updated_at: now,
        }];
        if let Some(art_url) = feed.as_ref().and_then(|f| f.artwork_url.as_ref()) {
            jobs.push(PostprocessJobRow {
                id: Uuid::new_v4().to_string(),
                module_id: "media_feeds".to_string(),
                catalog_item_id: catalog_item_id.clone(),
                media_file_id: Some(media_file_id.clone()),
                job_kind: PostProcessJobKind::FeedArtworkFetch.as_str().to_string(),
                status: "queued".to_string(),
                inode_lock_checked: true,
                dry_run: false,
                detail_json: json!({ "artwork_url": art_url }),
                created_at: now,
                updated_at: now,
            });
        }
        let _ = self.db.insert_postprocess_jobs_batch(&jobs).await;

        self.db
            .mark_rss_item_downloaded(
                &item.id,
                Some(&media_file_id),
                &dest_path.to_string_lossy(),
                downloaded,
            )
            .await?;

        self.events.publish(MonarrEvent::FeedDownloadProgress {
            source_kind: "rss".into(),
            item_id: item.id.clone(),
            channel_id: Some(item.feed_id.clone()),
            title: item.title.clone(),
            stage: "completed".into(),
            percent: Some(100.0),
            downloaded_bytes: downloaded,
            total_bytes: Some(downloaded),
            speed_bps: None,
            eta_secs: Some(0),
            at: Utc::now(),
        });

        self.events.publish(MonarrEvent::FileImported {
            catalog_item_id,
            kind: MediaKind::ChannelFeed,
            source_path: part_path,
            dest_path,
            hardlinked: false,
            media_file_id: Some(media_file_id),
            is_upgrade: false,
            quality_label: Some("rss".to_string()),
            release_group: None,
            custom_format_score: None,
            season: None,
            episode: None,
            at: Utc::now(),
        });

        Ok(())
    }

    async fn ensure_catalog_item_for_feed(
        &self,
        root: &Path,
        feed: Option<&RssFeedRow>,
        feed_title: &str,
        feed_id: &str,
    ) -> Result<String> {
        if let Some(f) = feed {
            if let Some(ref existing_id) = f.catalog_item_id {
                return Ok(existing_id.clone());
            }
        }
        let cid = format!("rss-feed-{feed_id}");
        let now = Utc::now();
        self.db
            .upsert_catalog_item(&CatalogItem {
                id: cid.clone(),
                kind: MediaKind::ChannelFeed,
                title: feed_title.to_string(),
                year: None,
                external_id: Some(feed_id.to_string()),
                monitored: feed.is_some_and(|f| f.enabled),
                quality_profile: "feeds-audio".to_string(),
                root_path: root.join(sanitize_path_segment(feed_title)),
                status: "continuing".to_string(),
                metadata_json: json!({
                    "source": "rss",
                    "feed_id": feed_id,
                    "feed_url": feed.map(|f| f.feed_url.as_str()),
                }),
                created_at: now,
                updated_at: now,
            })
            .await?;
        self.db.set_rss_feed_catalog_item(feed_id, &cid).await?;
        Ok(cid)
    }

    pub async fn apply_retention(&self) -> Result<usize> {
        let cfg = self.cfg.read().await.clone();
        let (feeds, _) = self.db.list_rss_feeds(None, 500, 0).await?;
        let mut pruned = 0usize;
        for f in feeds {
            let ret_days = f.retention_days.unwrap_or(cfg.retention_days);
            let max_keep = f.max_items_keep;
            if ret_days == 0 && max_keep.is_none() {
                continue;
            }
            let items = self.db.list_downloaded_rss_items_for_feed(&f.id).await?;
            let root = self.effective_feed_root(&cfg, Some(&f)).await;
            let cutoff =
                (ret_days > 0).then(|| Utc::now() - ChronoDuration::days(i64::from(ret_days)));
            for (idx, it) in items.iter().enumerate() {
                let over_count = max_keep.is_some_and(|m| idx >= m as usize);
                let over_age = cutoff.is_some_and(|c| {
                    it.published_at
                        .or(it.downloaded_at)
                        .is_some_and(|dt| dt < c)
                });
                if over_count || over_age {
                    if let Some(ref fp) = it.file_path {
                        if let Err(e) = remove_file_if_within_root(&root, Path::new(fp)).await {
                            warn!(item_id = %it.id, error = %e, "rss retention skipped protected file");
                            continue;
                        }
                    }
                    if let Some(ref mf) = it.media_file_id {
                        let _ = self.db.delete_media_file_by_id(mf).await;
                    }
                    let _ = self
                        .db
                        .set_rss_item_status(&it.id, "deleted", Some("retention_pruned"))
                        .await;
                    pruned += 1;
                }
            }
        }
        Ok(pruned)
    }
}

enum RssFetchOutcome {
    NotModified,
    Fetched {
        body: String,
        etag: Option<String>,
        last_modified: Option<String>,
    },
}

fn infer_enclosure_ext(url: &str, mime: Option<&str>) -> String {
    if let Ok(parsed) = Url::parse(url) {
        if let Some(seg) = parsed.path_segments().and_then(|mut s| s.next_back()) {
            if let Some((_, ext)) = seg.rsplit_once('.') {
                let clean = ext.trim().to_ascii_lowercase();
                if matches!(
                    clean.as_str(),
                    "mp3" | "m4a" | "mp4" | "mkv" | "webm" | "opus" | "ogg" | "flac" | "aac"
                ) {
                    return clean;
                }
            }
        }
    }
    match mime.map(|m| m.trim().to_ascii_lowercase()).as_deref() {
        Some("audio/mpeg" | "audio/mp3") => "mp3".into(),
        Some("audio/mp4" | "audio/x-m4a" | "audio/aac") => "m4a".into(),
        Some("audio/opus" | "audio/ogg") => "opus".into(),
        Some("audio/flac") => "flac".into(),
        Some("video/webm") => "webm".into(),
        _ => "mp4".into(),
    }
}

#[cfg(unix)]
fn stat_dev_ino_rss(path: &Path) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path)
        .map(|m| (m.dev(), m.ino()))
        .unwrap_or((0, 0))
}

#[cfg(not(unix))]
fn stat_dev_ino_rss(_path: &Path) -> (u64, u64) {
    (0, 0)
}

pub struct FeedsMediaModule {
    youtube: YouTubeEngine,
    rss: RssFeedEngine,
}

impl FeedsMediaModule {
    pub fn new(youtube: YouTubeEngine) -> Self {
        let rss = RssFeedEngine::from_youtube(&youtube);
        Self { youtube, rss }
    }

    pub fn with_rss(youtube: YouTubeEngine, rss: RssFeedEngine) -> Self {
        Self { youtube, rss }
    }

    pub fn youtube(&self) -> &YouTubeEngine {
        &self.youtube
    }

    pub fn rss(&self) -> &RssFeedEngine {
        &self.rss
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
        "YouTube OAuth subscription sync, selectable channel RSS polling, podcast enclosures, and first-class yt-dlp acquisition"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        debug!("feeds/youtube + rss module starting");
        tokio::try_join!(
            self.youtube.run_loop(cancel.clone()),
            self.rss.run_loop(cancel)
        )?;
        Ok(())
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
        assert!(FeedsDomain::is_safe_feed_url(
            "https://cdn.example.org/ep.mp3"
        ));
        assert!(FeedsDomain::is_safe_feed_url(
            "http://feeds.example.org/rss"
        ));

        assert!(!FeedsDomain::is_safe_feed_url("javascript:alert(1)"));
        assert!(!FeedsDomain::is_safe_feed_url("file:///etc/passwd"));
        assert!(!FeedsDomain::is_safe_feed_url("data:text/plain,hello"));
        assert!(!FeedsDomain::is_safe_feed_url(
            "https://user:pass@example.org/a.mp3"
        ));
        assert!(!FeedsDomain::is_safe_feed_url(
            "http://127.0.0.1:8080/a.mp3"
        ));
        assert!(!FeedsDomain::is_safe_feed_url(
            "http://169.254.169.254/latest/meta-data"
        ));
        assert!(!FeedsDomain::is_safe_feed_url(
            "http://192.168.1.5/media.mp4"
        ));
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

    #[test]
    fn parses_itunes_podcast_metadata_and_enclosures() {
        let podcast_rss = r#"<?xml version="1.0" encoding="UTF-8"?>
        <rss version="2.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd">
          <channel>
            <title>Systems Engineering Cast</title>
            <itunes:summary>Deep dives into Rust and ZFS</itunes:summary>
            <itunes:image href="https://cdn.example.org/artwork/cover.jpg" />
            <item>
              <title>Ep 1: Zero Copy</title>
              <guid>sec-ep-1</guid>
              <pubDate>Tue, 10 Mar 2026 10:00:00 +0000</pubDate>
              <enclosure url="https://cdn.example.org/ep1.m4a" length="4096" type="audio/mp4" />
            </item>
          </channel>
        </rss>"#;

        let meta = FeedsDomain::parse_feed_with_metadata(podcast_rss);
        assert_eq!(meta.title.as_deref(), Some("Systems Engineering Cast"));
        assert_eq!(
            meta.description.as_deref(),
            Some("Deep dives into Rust and ZFS")
        );
        assert_eq!(
            meta.artwork_url.as_deref(),
            Some("https://cdn.example.org/artwork/cover.jpg")
        );
        assert_eq!(meta.items.len(), 1);
        assert_eq!(meta.items[0].mime_type.as_deref(), Some("audio/mp4"));
    }

    #[tokio::test]
    async fn rss_feed_engine_downloads_dedups_blocks_ssrf_and_prunes_retention() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://127.0.0.1:{}", addr.port());

        let server_task = tokio::spawn(async move {
            for _ in 0..10 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let base = base_url.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let has_etag = req.to_ascii_lowercase().contains("if-none-match: \"v1\"");

                    if first_line.starts_with("GET /feed.xml") {
                        if has_etag {
                            let _ = sock
                                .write_all(b"HTTP/1.1 304 Not Modified\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                        } else {
                            let body = format!(
                                r#"<?xml version="1.0" encoding="utf-8"?>
<rss version="2.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd">
  <channel>
    <title>Mock Podcast</title>
    <description>Mock Desc</description>
    <item>
      <title>Episode One</title>
      <guid>ep-1</guid>
      <pubDate>Wed, 15 Apr 2026 12:00:00 +0000</pubDate>
      <enclosure url="{base}/ep1.mp3" length="14" type="audio/mpeg" />
    </item>
  </channel>
</rss>"#
                            );
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/rss+xml\r\nETag: \"v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                        }
                    } else if first_line.starts_with("GET /ep1.mp3") {
                        let payload = b"mock-mp3-audio";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(payload).await;
                    } else if first_line.starts_with("GET /redirect-ssrf") {
                        let resp = "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:9/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = sock.write_all(resp.as_bytes()).await;
                    }
                });
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let events = EventBus::default();
        let mut rx = events.subscribe();

        let cfg = FeedsDomainConfig {
            root_path: tmp.path().to_path_buf(),
            retention_days: 0,
            ..Default::default()
        };

        // Production SSRF client rejects 127.0.0.1 immediately
        let strict_engine = RssFeedEngine::new(cfg.clone(), db.clone(), events.clone());
        assert!(strict_engine
            .add_feed(AddRssFeedReq {
                feed_url: format!("http://127.0.0.1:{}/feed.xml", addr.port()),
                ..Default::default()
            })
            .await
            .is_err());

        // Test engine allowing loopback for local mock TcpListener, still blocking SSRF redirects
        let engine = RssFeedEngine::new(cfg, db.clone(), events).with_test_allow_loopback(true);

        // Redirect to 127.0.0.1 must be blocked by redirect policy
        assert!(engine
            .fetch_feed_xml(
                &format!("http://127.0.0.1:{}/redirect-ssrf", addr.port()),
                None,
                None
            )
            .await
            .is_err());

        // Dry-run preview does not persist
        let preview = engine
            .add_feed(AddRssFeedReq {
                feed_url: format!("http://127.0.0.1:{}/feed.xml", addr.port()),
                dry_run: true,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(preview["dry_run"], true);
        assert_eq!(preview["title"], "Mock Podcast");
        assert_eq!(preview["items_found"], 1);
        assert_eq!(db.list_rss_feeds(None, 10, 0).await.unwrap().1, 0);

        // Persist + initial poll
        let added = engine
            .add_feed(AddRssFeedReq {
                feed_url: format!("http://127.0.0.1:{}/feed.xml", addr.port()),
                ..Default::default()
            })
            .await
            .unwrap();
        let feed_id = added["feed"]["id"].as_str().unwrap().to_string();
        assert_eq!(added["poll"]["queued"], 1);

        // Re-poll hits 304 Not Modified
        let repoll = engine.poll_feed(&feed_id, false).await.unwrap();
        assert_eq!(repoll["not_modified"], true);

        // Process queued enclosure download
        let batch = engine.process_queue_batch(1).await.unwrap();
        assert_eq!(batch["succeeded"], 1);

        let (items, _) = db
            .list_rss_feed_items(Some(&feed_id), None, 10, 0)
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].status, "downloaded");
        let fp = PathBuf::from(items[0].file_path.as_ref().unwrap());
        assert!(fp.exists());
        assert_eq!(std::fs::read(&fp).unwrap(), b"mock-mp3-audio");

        let jobs = db.list_postprocess_jobs(None).await.unwrap();
        assert!(jobs
            .iter()
            .any(|j| j.job_kind == PostProcessJobKind::FeedMediainfoProbe.as_str()));

        let mut saw_rss_progress = false;
        let mut saw_rss_import = false;
        while let Ok(ev) = rx.try_recv() {
            match ev {
                MonarrEvent::FeedDownloadProgress { source_kind, .. } if source_kind == "rss" => {
                    saw_rss_progress = true;
                }
                MonarrEvent::FileImported {
                    kind: MediaKind::ChannelFeed,
                    ..
                } => {
                    saw_rss_import = true;
                }
                _ => {}
            }
        }
        assert!(saw_rss_progress);
        assert!(saw_rss_import);

        // Retention max_items_keep = 0? No, set retention_days = 1 & backdate item? Or set max_items_keep = 0!
        engine
            .update_feed(
                &feed_id,
                RssFeedPatch {
                    max_items_keep: Some(Some(0)),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let pruned = engine.apply_retention().await.unwrap();
        assert_eq!(pruned, 1);
        assert!(!fp.exists());

        server_task.abort();
    }

    #[test]
    fn add_rss_feed_req_accepts_url_alias() {
        let req: AddRssFeedReq =
            serde_json::from_value(serde_json::json!({"url": "https://example.com/feed.xml"}))
                .expect("deserialize AddRssFeedReq with url alias");
        assert_eq!(req.feed_url, "https://example.com/feed.xml");
    }
}
