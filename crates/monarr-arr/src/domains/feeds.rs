use crate::{sanitize_path_segment, ArrEcosystemRegistry};
use async_trait::async_trait;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_core::config::FeedsDomainConfig;
use monarr_core::{
    ArrCatalogDomain, ArrModuleMeta, CatalogItem, CatalogNode, DomainScoreResult, ExternalIdRef,
    MediaKind, Module, ModuleId, ReleaseGateStatus, Result, SearchQuery,
};
use monarr_db::Database;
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
    db: Database,
    cfg: FeedsDomainConfig,
}

impl FeedsMediaModule {
    pub fn new(db: Database, cfg: FeedsDomainConfig) -> Self {
        Self { db, cfg }
    }
}

#[async_trait]
impl Module for FeedsMediaModule {
    fn id(&self) -> ModuleId {
        ModuleId::MediaFeeds
    }

    fn display_name(&self) -> &'static str {
        "Channel & Podcast Feeds (Pinchflat/Podgrab)"
    }

    fn description(&self) -> &'static str {
        "Non-tracker YouTube/Podcast RSS/Atom feed ingestion with rolling retention windows"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        let count = self
            .db
            .list_catalog_items(Some(MediaKind::ChannelFeed))
            .await
            .map(|v| v.len())
            .unwrap_or(0);
        debug!(
            items = count,
            retention_days = self.cfg.retention_days,
            "feeds module active"
        );
        cancel.cancelled().await;
        Ok(())
    }
}
