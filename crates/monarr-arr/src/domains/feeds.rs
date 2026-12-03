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
use std::path::{Path, PathBuf};
use tokio_util::sync::CancellationToken;
use tracing::debug;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedFeedEntry {
    pub title: String,
    pub media_url: String,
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
    /// Parse RSS 2.0 / Atom channel or podcast feeds (YouTube Atom, Podgrab RSS enclosures).
    pub fn parse_feed_xml(xml: &str) -> Vec<ParsedFeedEntry> {
        let mut reader = Reader::from_str(xml);
        reader.config_mut().trim_text(true);
        let mut entries = Vec::new();
        let mut in_entry = false;
        let mut cur_tag = String::new();
        let mut title = String::new();
        let mut media_url = String::new();
        let mut published_at: Option<DateTime<Utc>> = None;
        let mut buf = Vec::new();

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
                        title.clear();
                        media_url.clear();
                        published_at = None;
                    } else if in_entry {
                        cur_tag = name.clone();
                        if name == "enclosure" || name == "link" || name == "content" {
                            for attr in e.attributes().flatten() {
                                let k =
                                    String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                                if k == "url"
                                    || (name == "link" && k == "href" && media_url.is_empty())
                                {
                                    media_url = String::from_utf8_lossy(&attr.value).to_string();
                                }
                            }
                        }
                    }
                }
                Ok(XmlEvent::Empty(ref e)) if in_entry => {
                    let name = String::from_utf8_lossy(e.name().as_ref())
                        .rsplit(':')
                        .next()
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if name == "enclosure" || name == "link" || name == "content" {
                        for attr in e.attributes().flatten() {
                            let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                            if k == "url" || (name == "link" && k == "href" && media_url.is_empty())
                            {
                                media_url = String::from_utf8_lossy(&attr.value).to_string();
                            }
                        }
                    }
                }
                Ok(XmlEvent::Text(ref e)) if in_entry => {
                    let txt = String::from_utf8_lossy(e.as_ref()).trim().to_string();
                    if txt.is_empty() {
                        continue;
                    }
                    match cur_tag.as_str() {
                        "title" => title.push_str(&txt),
                        "link" if media_url.is_empty() => media_url = txt,
                        "pubdate" | "published" | "updated" => {
                            published_at = DateTime::parse_from_rfc2822(&txt)
                                .or_else(|_| DateTime::parse_from_rfc3339(&txt))
                                .ok()
                                .map(|d| d.with_timezone(&Utc));
                        }
                        _ => {}
                    }
                }
                Ok(XmlEvent::End(ref e)) => {
                    let name = String::from_utf8_lossy(e.name().as_ref())
                        .rsplit(':')
                        .next()
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if name == "item" || name == "entry" {
                        if !title.is_empty() && !media_url.is_empty() {
                            entries.push(ParsedFeedEntry {
                                title: title.clone(),
                                media_url: media_url.clone(),
                                published_at,
                            });
                        }
                        in_entry = false;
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
