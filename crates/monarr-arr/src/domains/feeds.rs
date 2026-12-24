mod portable;

use super::feed_recycle::{
    canonical_receipt_id, format_revision_id, lookup_recycle_provenance_tx,
    parse_bound_feed_action, reconcile_recycle_intents, recycle_and_commit_feed_output,
    restore_staged_feed_output_with_auth, FeedRemovalError, FeedSource, ParsedFeedAction,
    RecycleCommitSummary, RestoreBinding,
};
use crate::domains::youtube::{presets, YouTubeEngine};
use crate::{sanitize_path_segment, ArrEcosystemRegistry};
use async_trait::async_trait;
use chrono::{DateTime, Datelike, Utc};
use monarr_core::config::FeedsDomainConfig;
use monarr_core::{
    ArrCatalogDomain, ArrModuleMeta, CatalogItem, CatalogNode, DomainScoreResult, EventBus,
    ExternalIdRef, ImportMode, MediaKind, Module, ModuleId, MonarrError, MonarrEvent,
    PostProcessJobKind, ReleaseGateStatus, Result, SearchQuery,
};
use monarr_db::rusqlite::{params, OptionalExtension};
use monarr_db::youtube::{
    NewRssFeedInput, NewRssFeedItemInput, PollInventory, RssFeedItemRow, RssFeedPatch, RssFeedRow,
};
use monarr_db::{Database, MediaFileEntry, PostprocessJobV2Row};
use monarr_kernel::{
    read_bounded_bytes, send_with_ssrf_redirects_with_policy, validate_http_url_with_policy,
    AdmissionKind, ContainerMemoryBudget, HttpClientPool, IpScopePolicy, SharedAdmissionController,
    MAX_SSRF_REDIRECT_HOPS,
};
use monarr_scoring::{evaluate_release, QualityProfile};
use monarr_storage::{PreparedFile, PublicationMode, PublicationReceipt, StorageEngine};
use quick_xml::events::Event as XmlEvent;
use quick_xml::Reader;
use reqwest::header::{
    CONTENT_RANGE, ETAG, IF_MODIFIED_SINCE, IF_NONE_MATCH, IF_RANGE, LAST_MODIFIED, RANGE,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::sync::{Notify, RwLock, Semaphore};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use url::Url;
use uuid::Uuid;

const RSS_PUBLICATION_KEY_PREFIX: &str = "publication.rss.v1.";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RssPublicationReceipt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    prepared: Option<PreparedFile>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    publication_receipt: Option<PublicationReceipt>,
    sha256: String,
    destination: PathBuf,
    source: PathBuf,
    item_id: String,
    feed_id: String,
    media_url: String,
    owner_id: String,
    file_id: String,
    root_path: PathBuf,
    #[serde(default)]
    policy_revision: String,
    committed: bool,
    retire: bool,
}

impl RssPublicationReceipt {
    fn occurrence_key(&self) -> String {
        format!("{}:{}", self.feed_id, self.item_id)
    }

    fn to_storage_receipt(&self) -> Result<Option<PublicationReceipt>> {
        let Some(ref prep) = self.prepared else {
            return Ok(None);
        };
        let rev = (!self.policy_revision.is_empty()).then(|| self.policy_revision.clone());
        let occ = self.occurrence_key();
        let mut receipt = if let Some(ref existing) = self.publication_receipt {
            if &existing.prepared != prep
                || existing.owner_id.as_deref() != Some(self.owner_id.as_str())
                || existing.occurrence_key.as_deref() != Some(occ.as_str())
                || (existing.committed && !self.committed)
                || (existing.retire && !self.retire)
            {
                return Err(MonarrError::Policy(
                    "rss storage publication receipt mismatch".into(),
                ));
            }
            existing.clone()
        } else {
            prep.to_receipt(
                PublicationMode::Move,
                Some(self.owner_id.clone()),
                rev,
                Some(occ),
            )
        };
        if self.committed {
            receipt.mark_committed();
        }
        receipt.retire = self.retire;
        Ok(Some(receipt))
    }
}

pub(super) fn rss_publication_key(item_id: &str) -> String {
    let digest = Sha256::digest(item_id.as_bytes());
    format!("{RSS_PUBLICATION_KEY_PREFIX}{}", hex::encode(digest))
}

fn url_fallback_title(raw_url: &str) -> String {
    let redacted = monarr_core::redact_url_secrets(raw_url.trim());
    if let Ok(mut parsed) = Url::parse(&redacted) {
        parsed.set_query(None);
        parsed.set_fragment(None);
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        let cleaned = parsed.to_string();
        if !cleaned.is_empty() {
            return cleaned;
        }
    }
    redacted
        .split(['?', '#'])
        .next()
        .unwrap_or("RSS Feed")
        .to_string()
}

fn rss_feed_policy_revision(feed: Option<&RssFeedRow>, feed_id: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"monarr:rss:policy:v1:");
    h.update(feed_id.as_bytes());
    if let Some(f) = feed {
        if let Some(ref pid) = f.preset_id {
            h.update(b"|preset:");
            h.update(pid.as_bytes());
        }
        if let Some(ref art) = f.artwork_url {
            h.update(b"|art:");
            h.update(art.as_bytes());
        }
    }
    hex::encode(&h.finalize()[..16])
}

fn build_rss_required_jobs(
    catalog_item_id: &str,
    media_file_id: &str,
    dest_path: &Path,
    feed: Option<&RssFeedRow>,
    payload_sha_hex: &str,
    policy_rev: &str,
    now: DateTime<Utc>,
) -> Vec<PostprocessJobV2Row> {
    let probe_op = PostProcessJobKind::FeedMediainfoProbe.as_str();
    let probe_dedup = Database::postprocess_dedup_key(payload_sha_hex, probe_op, policy_rev);
    let mut jobs = vec![PostprocessJobV2Row {
        id: format!("rss:{media_file_id}:probe:{}", &probe_dedup[..16]),
        module_id: "media_feeds".to_string(),
        catalog_item_id: Some(catalog_item_id.to_string()),
        media_file_id: Some(media_file_id.to_string()),
        job_kind: probe_op.to_string(),
        status: "queued".to_string(),
        priority: 50,
        attempts: 0,
        max_attempts: 5,
        next_run_at: now,
        started_at: None,
        finished_at: None,
        lease_owner: None,
        lease_expires_at: None,
        last_error: None,
        inode_lock_checked: true,
        dry_run: false,
        detail_json: json!({
            "path": dest_path.to_string_lossy(),
            "source_revision": payload_sha_hex,
            "operation": probe_op,
            "policy_or_recipe_revision": policy_rev,
            "dedup_key": probe_dedup,
        }),
        result_json: json!({}),
        created_at: now,
        updated_at: now,
    }];
    if let Some(art_url) = feed.and_then(|f| f.artwork_url.as_ref()) {
        let art_op = PostProcessJobKind::FeedArtworkFetch.as_str();
        let art_dedup = Database::postprocess_dedup_key(payload_sha_hex, art_op, policy_rev);
        jobs.push(PostprocessJobV2Row {
            id: format!("rss:{media_file_id}:art:{}", &art_dedup[..16]),
            module_id: "media_feeds".to_string(),
            catalog_item_id: Some(catalog_item_id.to_string()),
            media_file_id: Some(media_file_id.to_string()),
            job_kind: art_op.to_string(),
            status: "queued".to_string(),
            priority: 40,
            attempts: 0,
            max_attempts: 5,
            next_run_at: now,
            started_at: None,
            finished_at: None,
            lease_owner: None,
            lease_expires_at: None,
            last_error: None,
            inode_lock_checked: true,
            dry_run: false,
            detail_json: json!({
                "artwork_url": monarr_core::redact_url_secrets(art_url),
                "source_revision": payload_sha_hex,
                "operation": art_op,
                "policy_or_recipe_revision": policy_rev,
                "dedup_key": art_dedup,
            }),
            result_json: json!({}),
            created_at: now,
            updated_at: now,
        });
    }
    jobs
}

const MAX_RSS_BODY_BYTES: usize = 2 * 1024 * 1024;
const RSS_DOWNLOAD_CHUNK_BYTES: usize = 64 * 1024;
const MAX_OPML_BODY_BYTES: usize = 1024 * 1024;
const MAX_OPML_OUTLINES: usize = 500;
const MAX_ENCLOSURE_HISTORY_ENTRIES: usize = 32;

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpmlFeedEntry {
    pub title: String,
    pub feed_url: String,
    pub feed_kind: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpmlPreviewResult {
    pub feeds: Vec<OpmlFeedEntry>,
    pub total_outlines: usize,
    pub accepted_count: usize,
    pub rejected_count: usize,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct EnclosureHistoryEntry {
    media_url: String,
    expected_bytes: Option<u64>,
    mime_type: Option<String>,
    downloaded_bytes: Option<u64>,
    recorded_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PartialEnclosureState {
    media_url: String,
    etag: Option<String>,
    last_modified: Option<String>,
    bytes_written: u64,
    expected_total_bytes: Option<u64>,
    #[serde(default)]
    partial_sha256: Option<String>,
    updated_at: DateTime<Utc>,
}

struct EnclosureStreamSetup {
    resp: reqwest::Response,
    resume_offset: u64,
    etag: Option<String>,
    last_modified: Option<String>,
    total_bytes: Option<u64>,
    expected_response_bytes: Option<u64>,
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
    /// with no embedded credentials, no port 0, and public-only SSRF enforcement.
    pub fn validate_safe_feed_url(raw: &str) -> std::result::Result<Url, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("empty feed link".to_string());
        }
        let parsed = validate_http_url_with_policy(trimmed, IpScopePolicy::PublicOnly)
            .map_err(|e| e.to_string())?;
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err("credentials embedded in feed URL are rejected".to_string());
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
        reader.config_mut().trim_text(false);
        let mut meta = ParsedFeedMetadata::default();
        let mut in_entry = false;
        let mut in_channel_image = false;
        let mut cur_tag = String::new();
        let mut title = String::new();
        let mut alt_title = String::new();
        let mut desc = String::new();
        let mut img_url = String::new();
        let mut buf = Vec::new();

        loop {
            match reader.read_event_into(&mut buf) {
                Ok(XmlEvent::Start(ref e)) => {
                    let raw = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                    let local = raw.rsplit(':').next().unwrap_or("").to_string();
                    if local == "item" || local == "entry" {
                        in_entry = true;
                        cur_tag.clear();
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
                                img_url.clear();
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
                    if txt.is_empty() {
                        continue;
                    }
                    let local = cur_tag.rsplit(':').next().unwrap_or("");
                    if in_channel_image && local == "url" {
                        img_url.push_str(&txt);
                    } else if !in_channel_image {
                        match (cur_tag.as_str(), local) {
                            ("title", _) if meta.title.is_none() => title.push_str(&txt),
                            (_, "title") if meta.title.is_none() && alt_title.is_empty() => {
                                alt_title.push_str(&txt);
                            }
                            (_, "description" | "subtitle" | "summary")
                                if meta.description.is_none() =>
                            {
                                desc.push_str(&txt);
                            }
                            _ => {}
                        }
                    }
                }
                Ok(XmlEvent::GeneralRef(ref e)) if !in_entry => {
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
                        if in_channel_image && local == "url" {
                            img_url.push_str(&resolved);
                        } else if !in_channel_image {
                            match (cur_tag.as_str(), local) {
                                ("title", _) if meta.title.is_none() => title.push_str(&resolved),
                                (_, "title") if meta.title.is_none() && alt_title.is_empty() => {
                                    alt_title.push_str(&resolved);
                                }
                                (_, "description" | "subtitle" | "summary")
                                    if meta.description.is_none() =>
                                {
                                    desc.push_str(&resolved);
                                }
                                _ => {}
                            }
                        }
                    }
                }
                Ok(XmlEvent::CData(ref e)) if !in_entry => {
                    let txt = String::from_utf8_lossy(e.as_ref()).into_owned();
                    if !txt.is_empty() && !in_channel_image {
                        let local = cur_tag.rsplit(':').next().unwrap_or("");
                        match (cur_tag.as_str(), local) {
                            ("title", _) if meta.title.is_none() => title.push_str(&txt),
                            (_, "title") if meta.title.is_none() && alt_title.is_empty() => {
                                alt_title.push_str(&txt);
                            }
                            (_, "description" | "subtitle" | "summary")
                                if meta.description.is_none() =>
                            {
                                desc.push_str(&txt);
                            }
                            _ => {}
                        }
                    }
                }
                Ok(XmlEvent::End(ref e)) => {
                    let raw = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                    let local = raw.rsplit(':').next().unwrap_or("");
                    if local == "item" || local == "entry" {
                        in_entry = false;
                    } else if local == "image" {
                        in_channel_image = false;
                        img_url.clear();
                    } else if !in_entry {
                        if in_channel_image && local == "url" {
                            let candidate = img_url.trim();
                            if meta.artwork_url.is_none()
                                && !candidate.is_empty()
                                && (Self::is_safe_feed_url(candidate) || allow_loopback_test)
                            {
                                meta.artwork_url = Some(candidate.to_string());
                            }
                            img_url.clear();
                        } else if !in_channel_image && raw == "title" && meta.title.is_none() {
                            let t = title.trim();
                            if !t.is_empty() {
                                meta.title = Some(t.to_string());
                            }
                        } else if !in_channel_image && local == "title" && meta.title.is_none() {
                            let t = alt_title.trim();
                            if !t.is_empty() {
                                meta.title = Some(t.to_string());
                            }
                        } else if !in_channel_image
                            && matches!(local, "description" | "subtitle" | "summary")
                            && meta.description.is_none()
                        {
                            let d = desc.trim();
                            if !d.is_empty() {
                                meta.description = Some(d.to_string());
                            }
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
        let mut cur_local = String::new();
        let mut title = String::new();
        let mut alt_title = String::new();
        let mut enclosure_url = String::new();
        let mut fallback_url = String::new();
        let mut link_buf = String::new();
        let mut mime_type: Option<String> = None;
        let mut byte_length: Option<u64> = None;
        let mut guid = String::new();
        let mut guid_buf = String::new();
        let mut date_buf = String::new();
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
                            *mime_type = typ_val;
                            *byte_length = len_val;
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
                            *mime_type = typ_val;
                            *byte_length = len_val;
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
                    let raw = String::from_utf8_lossy(e.name().as_ref()).to_ascii_lowercase();
                    let name = raw.rsplit(':').next().unwrap_or("").to_string();
                    if name == "item" || name == "entry" {
                        in_entry = true;
                        cur_tag.clear();
                        cur_local.clear();
                        title.clear();
                        alt_title.clear();
                        enclosure_url.clear();
                        fallback_url.clear();
                        link_buf.clear();
                        mime_type = None;
                        byte_length = None;
                        guid.clear();
                        guid_buf.clear();
                        date_buf.clear();
                        published_at = None;
                    } else if in_entry {
                        cur_tag = raw;
                        cur_local = name.clone();
                        match name.as_str() {
                            "link" => link_buf.clear(),
                            "guid" | "id" => guid_buf.clear(),
                            "pubdate" | "published" | "updated" => date_buf.clear(),
                            _ => {}
                        }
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
                    if txt.is_empty() {
                        continue;
                    }
                    match (cur_tag.as_str(), cur_local.as_str()) {
                        ("title", _) => title.push_str(&txt),
                        (_, "title") if title.is_empty() => alt_title.push_str(&txt),
                        (_, "link") if fallback_url.is_empty() => link_buf.push_str(&txt),
                        (_, "guid" | "id") if guid.is_empty() => guid_buf.push_str(&txt),
                        (_, "pubdate" | "published" | "updated") if published_at.is_none() => {
                            date_buf.push_str(&txt);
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
                        match (cur_tag.as_str(), cur_local.as_str()) {
                            ("title", _) => title.push_str(&resolved),
                            (_, "title") if title.is_empty() => alt_title.push_str(&resolved),
                            (_, "link") if fallback_url.is_empty() => link_buf.push_str(&resolved),
                            (_, "guid" | "id") if guid.is_empty() => guid_buf.push_str(&resolved),
                            _ => {}
                        }
                    }
                }
                Ok(XmlEvent::CData(ref e)) if in_entry => {
                    let txt = String::from_utf8_lossy(e.as_ref()).into_owned();
                    if !txt.is_empty() {
                        match (cur_tag.as_str(), cur_local.as_str()) {
                            ("title", _) => title.push_str(&txt),
                            (_, "title") if title.is_empty() => alt_title.push_str(&txt),
                            (_, "link") if fallback_url.is_empty() => link_buf.push_str(&txt),
                            (_, "guid" | "id") if guid.is_empty() => guid_buf.push_str(&txt),
                            (_, "pubdate" | "published" | "updated") if published_at.is_none() => {
                                date_buf.push_str(&txt);
                            }
                            _ => {}
                        }
                    }
                }
                Ok(XmlEvent::End(ref e)) => {
                    let name = String::from_utf8_lossy(e.name().as_ref())
                        .rsplit(':')
                        .next()
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if in_entry {
                        match name.as_str() {
                            "link" if fallback_url.is_empty() => {
                                let t = link_buf.trim();
                                if !t.is_empty() {
                                    fallback_url = t.to_string();
                                }
                                link_buf.clear();
                            }
                            "guid" | "id" if guid.is_empty() => {
                                let t = guid_buf.trim();
                                if !t.is_empty() {
                                    guid = t.to_string();
                                }
                                guid_buf.clear();
                            }
                            "pubdate" | "published" | "updated" if published_at.is_none() => {
                                let t = date_buf.trim();
                                if !t.is_empty() {
                                    published_at = DateTime::parse_from_rfc2822(t)
                                        .or_else(|_| DateTime::parse_from_rfc3339(t))
                                        .ok()
                                        .map(|d| d.with_timezone(&Utc));
                                }
                                date_buf.clear();
                            }
                            _ => {}
                        }
                    }
                    if name == "item" || name == "entry" {
                        let chosen_title = if !title.trim().is_empty() {
                            title.trim()
                        } else {
                            alt_title.trim()
                        };
                        let candidate_url = if !enclosure_url.is_empty() {
                            &enclosure_url
                        } else {
                            &fallback_url
                        };
                        let url_ok = Self::is_safe_feed_url(candidate_url)
                            || (cfg!(test) && allow_loopback_test);
                        if !chosen_title.is_empty() && url_ok {
                            entries.push(FeedEnclosureItem {
                                title: chosen_title.to_string(),
                                media_url: candidate_url.trim().to_string(),
                                mime_type: mime_type.clone(),
                                byte_length,
                                guid: (!guid.is_empty()).then(|| guid.clone()),
                                published_at,
                            });
                        }
                        in_entry = false;
                    }
                    cur_tag.clear();
                    cur_local.clear();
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
        reader.config_mut().trim_text(false);
        let mut entries = Vec::new();
        let mut in_entry = false;
        let mut cur_tag = String::new();
        let mut video_id = String::new();
        let mut title = String::new();
        let mut alt_title = String::new();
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
                        alt_title.clear();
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
                    if txt.is_empty() {
                        continue;
                    }
                    let local = cur_tag.rsplit(':').next().unwrap_or("");
                    match (cur_tag.as_str(), local) {
                        ("yt:videoid", _) | (_, "videoid") => video_id.push_str(txt.trim()),
                        ("media:description", _) | (_, "description") => {
                            description.push_str(&txt);
                        }
                        ("title", _) => title.push_str(&txt),
                        (_, "title") if title.is_empty() => alt_title.push_str(&txt),
                        (_, "published") => {
                            let t = txt.trim();
                            if published_at.is_none() && !t.is_empty() {
                                published_at = DateTime::parse_from_rfc3339(t)
                                    .ok()
                                    .map(|d| d.with_timezone(&Utc));
                            }
                        }
                        (_, "updated") if published_at.is_none() => {
                            let t = txt.trim();
                            if !t.is_empty() {
                                published_at = DateTime::parse_from_rfc3339(t)
                                    .ok()
                                    .map(|d| d.with_timezone(&Utc));
                            }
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
                            ("title", _) => title.push_str(&resolved),
                            (_, "title") if title.is_empty() => alt_title.push_str(&resolved),
                            _ => {}
                        }
                    }
                }
                Ok(XmlEvent::CData(ref e)) if in_entry => {
                    let txt = String::from_utf8_lossy(e.as_ref()).into_owned();
                    if !txt.is_empty() {
                        let local = cur_tag.rsplit(':').next().unwrap_or("");
                        match (cur_tag.as_str(), local) {
                            ("media:description", _) | (_, "description") => {
                                description.push_str(&txt);
                            }
                            ("title", _) => title.push_str(&txt),
                            (_, "title") if title.is_empty() => alt_title.push_str(&txt),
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
                        let chosen_title = if !title.trim().is_empty() {
                            title.trim().to_string()
                        } else {
                            alt_title.trim().to_string()
                        };
                        if !video_id.is_empty() && !chosen_title.is_empty() {
                            let final_url = if url.is_empty() {
                                format!("https://www.youtube.com/watch?v={video_id}")
                            } else {
                                url.clone()
                            };
                            let is_short = final_url.contains("/shorts/");
                            let desc_trimmed = description.trim();
                            entries.push(YouTubeAtomEntry {
                                video_id: video_id.clone(),
                                title: chosen_title,
                                url: final_url,
                                published_at,
                                thumbnail_url: thumbnail_url.clone(),
                                description: if desc_trimmed.is_empty() {
                                    None
                                } else {
                                    Some(desc_trimmed.to_string())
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
        let cutoff = monarr_core::utc_days_ago(Utc::now(), u64::from(retention_days.max(1)));
        entries
            .into_iter()
            .filter(|e| e.published_at.is_none_or(|dt| dt >= cutoff))
            .collect()
    }

    /// Bounded OPML preview using existing XML parsing without any network fetching.
    /// Rejects local file URLs and non-public/private URLs without exposing them.
    pub fn preview_opml(xml: &str) -> Result<OpmlPreviewResult> {
        if xml.len() > MAX_OPML_BODY_BYTES {
            return Err(MonarrError::Policy(format!(
                "OPML payload exceeds max size ({} > {MAX_OPML_BODY_BYTES})",
                xml.len()
            )));
        }
        let mut reader = Reader::from_str(xml);
        reader.config_mut().trim_text(true);
        let mut buf = Vec::new();
        let mut seen_urls = std::collections::HashSet::new();
        let mut result = OpmlPreviewResult::default();

        loop {
            match reader.read_event_into(&mut buf) {
                Ok(XmlEvent::Start(ref e)) | Ok(XmlEvent::Empty(ref e)) => {
                    let local = String::from_utf8_lossy(e.name().as_ref())
                        .rsplit(':')
                        .next()
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if local == "outline" {
                        let mut xml_url: Option<String> = None;
                        let mut title_attr: Option<String> = None;
                        let mut text_attr: Option<String> = None;
                        let mut type_attr: Option<String> = None;
                        let mut desc_attr: Option<String> = None;
                        for attr in e.attributes().flatten() {
                            let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
                            let v = attr
                                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                                .map(|c| c.into_owned())
                                .unwrap_or_else(|_| {
                                    String::from_utf8_lossy(&attr.value).to_string()
                                });
                            let trimmed = v.trim();
                            if trimmed.is_empty() {
                                continue;
                            }
                            match k.as_str() {
                                "xmlurl" => xml_url = Some(trimmed.to_string()),
                                "title" => title_attr = Some(trimmed.to_string()),
                                "text" => text_attr = Some(trimmed.to_string()),
                                "type" => type_attr = Some(trimmed.to_ascii_lowercase()),
                                "description" => desc_attr = Some(trimmed.to_string()),
                                _ => {}
                            }
                        }
                        if let Some(raw_url) = xml_url {
                            result.total_outlines += 1;
                            if result.feeds.len() >= MAX_OPML_OUTLINES {
                                result.truncated = true;
                                break;
                            }
                            match Self::validate_safe_feed_url(&raw_url) {
                                Ok(parsed) => {
                                    let canonical = parsed.to_string();
                                    if seen_urls.insert(canonical.clone()) {
                                        let feed_kind = match type_attr.as_deref() {
                                            Some("atom") => "atom".to_string(),
                                            _ => "podcast".to_string(),
                                        };
                                        let title = title_attr
                                            .or(text_attr)
                                            .unwrap_or_else(|| canonical.clone());
                                        result.feeds.push(OpmlFeedEntry {
                                            title,
                                            feed_url: canonical,
                                            feed_kind,
                                            description: desc_attr,
                                        });
                                        result.accepted_count += 1;
                                    }
                                }
                                Err(_) => {
                                    // Never expose rejected local/private URLs in preview output.
                                    result.rejected_count += 1;
                                }
                            }
                        }
                    }
                }
                Ok(XmlEvent::Eof) => break,
                Err(e) => {
                    return Err(MonarrError::Config(format!("invalid OPML XML: {e}")));
                }
                _ => {}
            }
            buf.clear();
        }
        Ok(result)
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
    pub bucket_id: Option<String>,
    pub dry_run: bool,
}

const POLL_BATCH: usize = 64;
const RETENTION_PAGE: usize = 64;

#[derive(Serialize, Deserialize, Default)]
struct PollCursor {
    after: String,
    through: Option<String>,
}

/// Advance only after an entire batch has been attempted. Interrupted batches
/// can be repeated by the existing per-item deduplication logic.
pub(super) async fn poll_inventory<F, Fut>(
    db: &Database,
    inventory: PollInventory,
    notify: &Notify,
    mut poll: F,
) -> Result<Value>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = Result<Value>>,
{
    let (key, polled_key, queued_key, id_key) = match inventory {
        PollInventory::Rss => ("rss.poll.cursor", "feeds_polled", "items_queued", "feed_id"),
        PollInventory::YouTube => (
            "youtube.poll.cursor",
            "channels_polled",
            "videos_queued",
            "channel_id",
        ),
    };
    let mut cursor: PollCursor = db
        .get_kv(key)
        .await?
        .map(serde_json::from_value)
        .transpose()
        .map_err(|e| MonarrError::Database(e.to_string()))?
        .unwrap_or_default();
    let (mut polled, mut queued, mut failed) = (0usize, 0u64, 0usize);
    let mut errors = Vec::new();
    loop {
        let (bound, ids) = db
            .enabled_poll_ids(
                inventory,
                &cursor.after,
                cursor.through.as_deref(),
                POLL_BATCH,
            )
            .await?;
        if cursor.through.is_none() && !ids.is_empty() {
            cursor.through = Some(bound.clone());
            db.set_kv(key, &json!(cursor)).await?;
        }
        let mut page_queued = 0;
        for id in &ids {
            match poll(id.clone()).await {
                Ok(result) if result.get("disabled") == Some(&Value::Bool(true)) => {}
                Ok(result) => {
                    polled += 1;
                    page_queued += result.get("queued").and_then(Value::as_u64).unwrap_or(0);
                }
                Err(err) => {
                    failed += 1;
                    if errors.len() < 100 {
                        errors.push(json!({(id_key): id, "error": err.to_string()}));
                    }
                }
            }
        }
        if page_queued > 0 {
            queued += page_queued;
            notify.notify_one();
        }
        if ids.len() < POLL_BATCH || ids.last() == Some(&bound) {
            if cursor.through.is_some() {
                db.set_kv(key, &json!(PollCursor::default())).await?;
            }
            break;
        }
        cursor.after = ids
            .last()
            .cloned()
            .ok_or_else(|| MonarrError::Internal("empty poll page".into()))?;
        db.set_kv(key, &json!(cursor)).await?;
    }
    Ok(json!({(polled_key): polled, (queued_key): queued, "errors": errors, "error_count": failed}))
}

#[derive(Clone)]
pub struct RssFeedEngine {
    cfg: Arc<RwLock<FeedsDomainConfig>>,
    db: Database,
    events: EventBus,
    admission: SharedAdmissionController,
    dl_sem: Arc<Semaphore>,
    queue_notify: Arc<Notify>,
    poll_lock: Arc<tokio::sync::Mutex<()>>,
    active_downloads: Arc<Mutex<HashMap<String, (String, CancellationToken)>>>,
    #[cfg(test)]
    test_allow_loopback: bool,
}

struct RssActiveDownloadGuard {
    active: Arc<Mutex<HashMap<String, (String, CancellationToken)>>>,
    item_id: String,
}

impl Drop for RssActiveDownloadGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.active.lock() {
            guard.remove(&self.item_id);
        }
    }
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
        Self {
            cfg,
            db,
            events,
            admission,
            dl_sem: Arc::new(Semaphore::new(1)),
            queue_notify: Arc::new(Notify::new()),
            poll_lock: Arc::new(tokio::sync::Mutex::new(())),
            active_downloads: Arc::new(Mutex::new(HashMap::new())),
            #[cfg(test)]
            test_allow_loopback: false,
        }
    }

    #[cfg(test)]
    pub fn with_test_allow_loopback(mut self, allow: bool) -> Self {
        self.test_allow_loopback = allow;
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
            let parsed =
                validate_http_url_with_policy(raw, IpScopePolicy::AllowPrivateButBlockMetadata)?;
            if !parsed.username().is_empty() || parsed.password().is_some() {
                return Err(MonarrError::Policy(
                    "unsafe feed URL: credentials embedded in feed URL are rejected".into(),
                ));
            }
            return Ok(parsed);
        }
        FeedsDomain::validate_safe_feed_url(raw)
            .map_err(|e| MonarrError::Policy(format!("unsafe feed URL: {e}")))
    }

    pub async fn run_loop(&self, cancel: CancellationToken) -> Result<()> {
        self.run_loop_with_retention_interval(cancel, Duration::from_secs(6 * 3600))
            .await
    }

    async fn run_loop_with_retention_interval(
        &self,
        cancel: CancellationToken,
        retention_interval: Duration,
    ) -> Result<()> {
        if let Ok(reset) = self.db.reset_stale_downloading_rss_items().await {
            if reset > 0 {
                info!(reset, "re-queued interrupted RSS downloads from prior run");
            }
        }
        if let Err(err) = self.reconcile_pending_publications().await {
            warn!(error = %err, "initial RSS receipt recovery failed");
        }
        let recycle_roots = self.collect_recycle_roots().await;
        match reconcile_recycle_intents(&self.db, FeedSource::Rss, &recycle_roots).await {
            Ok(n) if n > 0 => info!(reconciled = n, "reconciled interrupted RSS recycle intents"),
            Ok(_) => {}
            Err(err) => warn!(error = %err, "initial RSS recycle intent reconciliation failed"),
        }
        let poll_secs = self.cfg.read().await.rss_poll_interval_secs.max(60);
        let mut poll_tick = tokio::time::interval(Duration::from_secs(poll_secs));
        let mut queue_tick = tokio::time::interval(Duration::from_secs(30));
        let mut retention_tick = tokio::time::interval(retention_interval);
        // A long download blocks this loop. Missed ticks must not then run as a burst.
        for tick in [&mut poll_tick, &mut queue_tick, &mut retention_tick] {
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        }
        poll_tick.tick().await;
        retention_tick.tick().await;

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    debug!("rss feed engine cancelled");
                    break;
                }
                _ = self.queue_notify.notified() => {
                    if let Err(e) = self.process_queue_batch(8).await {
                        warn!(error = %e, "rss download queue pass failed");
                    }
                }
                _ = queue_tick.tick() => {
                    if let Err(e) = self.process_queue_batch(4).await {
                        warn!(error = %e, "scheduled rss download queue pass failed");
                    }
                }
                _ = poll_tick.tick() => {
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        result = self.poll_enabled_feeds() => if let Err(e) = result {
                            warn!(error = %e, "scheduled rss feed poll failed");
                        }
                    }
                }
                _ = retention_tick.tick() => {
                    // Scheduled retention is preview only until recoverable
                    // staging lands. Log the count and never identifiers.
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        result = self.preview_retention() => match result {
                            Ok(candidates) => info!(
                                candidates = candidates.len(),
                                "rss retention preview finished, nothing removed"
                            ),
                            Err(e) => warn!(error = %e, "rss retention preview failed"),
                        }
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
            RssFetchOutcome::NotModified { .. } => ParsedFeedMetadata::default(),
        };

        let resolved_title = req
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or(meta.title.clone())
            .unwrap_or_else(|| url_fallback_title(&req.feed_url));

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
                bucket_id: req.bucket_id,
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

    /// SSRF-safe probe of a direct RSS/Atom podcast feed URL for unified search preview.
    pub async fn probe_feed_for_unified(&self, feed_url: &str) -> Result<Value> {
        self.validate_url_and_resolved_ips(feed_url).await?;
        let fetched = self.fetch_feed_xml(feed_url, None, None).await?;
        let meta = match fetched {
            RssFetchOutcome::Fetched { body, .. } => {
                FeedsDomain::parse_feed_with_metadata_inner(&body, self.allow_loopback_in_tests())
            }
            RssFetchOutcome::NotModified { .. } => ParsedFeedMetadata::default(),
        };
        let title = meta
            .title
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| url_fallback_title(feed_url));
        Ok(json!({
            "title": title,
            "description": meta.description,
            "artwork_url": meta.artwork_url,
            "feed_url": feed_url,
            "item_count": meta.items.len(),
        }))
    }

    pub fn preview_opml(&self, xml: &str) -> Result<OpmlPreviewResult> {
        FeedsDomain::preview_opml(xml)
    }

    pub async fn export_opml(&self) -> Result<Value> {
        portable::export_opml(self).await
    }

    pub async fn portable_opml_import(&self, xml: &str, apply: bool) -> Result<Value> {
        portable::portable_opml_import(self, xml, apply).await
    }

    pub async fn import_opml(&self, xml: &str, dry_run: bool, enabled: bool) -> Result<Value> {
        let preview = self.preview_opml(xml)?;
        if dry_run {
            return Ok(json!({
                "dry_run": true,
                "preview": preview,
            }));
        }
        let poll_interval_secs = self.cfg.read().await.rss_poll_interval_secs;
        let mut existing_by_url: HashMap<String, String> = self
            .db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare("SELECT id, feed_url FROM rss_feeds")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut map = HashMap::new();
                for r in rows {
                    let (id, url) = r.map_err(|e| MonarrError::Database(e.to_string()))?;
                    map.insert(url, id);
                }
                Ok(map)
            })
            .await?;
        let mut seen_urls = HashSet::new();
        let mut imported_count = 0usize;
        let mut skipped_count = 0usize;
        let mut feed_ids = Vec::with_capacity(preview.feeds.len());
        for entry in preview.feeds {
            if !seen_urls.insert(entry.feed_url.clone()) {
                skipped_count += 1;
                continue;
            }
            if let Some(existing_id) = existing_by_url.get(&entry.feed_url) {
                feed_ids.push(existing_id.clone());
                skipped_count += 1;
                continue;
            }
            let feed_id = format!(
                "rss-{}",
                &hex::encode(Sha256::digest(entry.feed_url.as_bytes()))[..16]
            );
            let row = self
                .db
                .upsert_rss_feed(&NewRssFeedInput {
                    id: feed_id,
                    title: entry.title,
                    feed_url: entry.feed_url.clone(),
                    feed_kind: map_opml_feed_kind_for_import(&entry.feed_kind),
                    enabled,
                    description: entry.description,
                    poll_interval_secs,
                    ..Default::default()
                })
                .await?;
            existing_by_url.insert(entry.feed_url, row.id.clone());
            feed_ids.push(row.id);
            imported_count += 1;
        }
        Ok(json!({
            "imported_count": imported_count,
            "skipped_count": skipped_count,
            "rejected_count": preview.rejected_count,
            "truncated": preview.truncated,
            "feed_ids": feed_ids,
        }))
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
        if let Ok(guard) = self.active_downloads.lock() {
            for (feed_id, token) in guard.values() {
                if feed_id == id {
                    token.cancel();
                }
            }
        }
        let feed_id_owned = id.to_string();
        let item_ids: Vec<String> = self
            .db
            .with_conn(move |conn| {
                let mut stmt = conn
                    .prepare("SELECT id FROM rss_feed_items WHERE feed_id = ?1")
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(params![feed_id_owned], |r| r.get::<_, String>(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(r.map_err(|e| MonarrError::Database(e.to_string()))?);
                }
                Ok(out)
            })
            .await
            .unwrap_or_default();
        let deleted = self.db.delete_rss_feed(id).await?;
        if !deleted {
            return Err(MonarrError::NotFound(format!("rss feed '{id}' not found")));
        }
        if !item_ids.is_empty() {
            let _ = self
                .db
                .with_conn(move |conn| {
                    for iid in item_ids {
                        let pkey = format!("rss.enclosure.partial.v1.{iid}");
                        let hkey = format!("rss.enclosure.history.v1.{iid}");
                        let rkey = rss_publication_key(&iid);
                        let _ = conn.execute(
                            "DELETE FROM kv_settings WHERE key IN (?1, ?2)",
                            params![pkey, hkey],
                        );
                        let _ = conn.execute(
                            "DELETE FROM kv_settings WHERE key = ?1 AND COALESCE(json_extract(value_json, '$.committed'), 0) = 0",
                            params![rkey],
                        );
                    }
                    Ok(())
                })
                .await;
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

    /// Inspect persisted item -> catalog -> media_file -> revision -> publication receipt provenance across reopens.
    pub async fn item_provenance(&self, item_id: &str) -> Result<Value> {
        let item = self
            .db
            .get_rss_feed_item(item_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("rss item '{item_id}' not found")))?;
        let feed = self.db.get_rss_feed(&item.feed_id).await?;
        let media_file = if let Some(ref mf_id) = item.media_file_id {
            self.db.get_media_file(mf_id).await?
        } else {
            None
        };
        let mf_id_for_conn = item.media_file_id.clone();
        let item_id_owned = item.id.clone();
        let (revision, recycle_prov) = self
            .db
            .with_conn(move |conn| {
                let rev: Option<(String, String)> = if let Some(ref mf_id) = mf_id_for_conn {
                    conn.query_row(
                        "SELECT lower(hex(sha256)), stat_token FROM media_file_revisions WHERE media_file_id = ?1",
                        params![mf_id],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                } else {
                    None
                };
                let recycled = lookup_recycle_provenance_tx(conn, FeedSource::Rss, &item_id_owned)?;
                Ok((rev, recycled))
            })
            .await?;
        let receipt = self.db.get_kv(&rss_publication_key(item_id)).await?;
        let occurrence_id = recycle_prov
            .as_ref()
            .and_then(|r| r.occurrence_id.clone())
            .unwrap_or_else(|| format!("{}:{}", item.feed_id, item.id));
        let eff_media_file_id = item
            .media_file_id
            .clone()
            .or_else(|| recycle_prov.as_ref().and_then(|r| r.media_file_id.clone()));
        let eff_file_path = item
            .file_path
            .clone()
            .or_else(|| recycle_prov.as_ref().and_then(|r| r.file_path.clone()));
        let eff_sha256_hex = revision
            .as_ref()
            .map(|(s, _)| s.clone())
            .or_else(|| recycle_prov.as_ref().and_then(|r| r.sha256_hex.clone()));
        let eff_stat_token = revision
            .as_ref()
            .map(|(_, t)| t.clone())
            .or_else(|| recycle_prov.as_ref().and_then(|r| r.stat_token.clone()));
        let eff_revision_id =
            format_revision_id(eff_media_file_id.as_deref(), eff_sha256_hex.as_deref())
                .or_else(|| recycle_prov.as_ref().and_then(|r| r.revision_id.clone()));
        let eff_receipt_id = recycle_prov
            .as_ref()
            .and_then(|r| r.receipt_id.clone())
            .or_else(|| {
                eff_file_path.as_deref().map(|p| {
                    canonical_receipt_id(FeedSource::Rss, &item.id, p, eff_media_file_id.as_deref())
                })
            });
        let eff_catalog_item_id = media_file
            .as_ref()
            .map(|m| m.catalog_item_id.clone())
            .or_else(|| {
                recycle_prov
                    .as_ref()
                    .and_then(|r| r.catalog_item_id.clone())
            })
            .or_else(|| feed.as_ref().and_then(|f| f.catalog_item_id.clone()));

        Ok(json!({
            "source": "rss",
            "item_id": item.id,
            "feed_id": item.feed_id,
            "item_guid": item.item_guid,
            "occurrence_key": format!("{}:{}", item.feed_id, item.id),
            "occurrence_id": occurrence_id,
            "receipt_id": eff_receipt_id,
            "recycle_operation_id": recycle_prov.as_ref().and_then(|r| r.committed_operation_id.clone()),
            "restored_operation_id": recycle_prov.as_ref().and_then(|r| r.restored_operation_id.clone()),
            "status": item.status,
            "catalog_item_id": eff_catalog_item_id,
            "media_file_id": eff_media_file_id,
            "revision_id": eff_revision_id,
            "file_path": eff_file_path,
            "sha256_hex": eff_sha256_hex,
            "stat_token": eff_stat_token,
            "publication_receipt": receipt,
        }))
    }

    pub async fn restore_recycled_item_with_auth<F, Fut>(
        &self,
        item_id: &str,
        operation: &str,
        occurrence_id: &str,
        receipt_id: &str,
        dry_run: bool,
        authorize_commit: F,
    ) -> Result<Value>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        let item = self
            .db
            .get_rss_feed_item(item_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("rss item '{item_id}' not found")))?;
        let feed = self.db.get_rss_feed(&item.feed_id).await?;
        let cfg = self.cfg.read().await.clone();
        let feed_root = self.effective_feed_root(&cfg, feed.as_ref()).await;
        presets::validate_output_root(&cfg, &feed_root, &[])?;
        let allowed_roots = [feed_root];
        restore_staged_feed_output_with_auth(
            &self.db,
            operation,
            dry_run,
            RestoreBinding {
                expected_source: FeedSource::Rss,
                expected_item_id: item_id,
                expected_occurrence_id: occurrence_id,
                expected_receipt_id: receipt_id,
                allowed_roots: &allowed_roots,
            },
            authorize_commit,
        )
        .await
    }

    #[allow(dead_code)]
    pub async fn restore_recycled_item(
        &self,
        item_id: &str,
        operation: &str,
        occurrence_id: &str,
        receipt_id: &str,
        dry_run: bool,
    ) -> Result<Value> {
        self.restore_recycled_item_with_auth(
            item_id,
            operation,
            occurrence_id,
            receipt_id,
            dry_run,
            || std::future::ready(Ok(())),
        )
        .await
    }

    pub async fn item_action_with_auth<F, Fut>(
        &self,
        item_id: &str,
        action: &str,
        mut authorize_commit: F,
    ) -> Result<Value>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<()>>,
    {
        let parsed = parse_bound_feed_action(action)?;
        match parsed {
            ParsedFeedAction::Provenance => return self.item_provenance(item_id).await,
            ParsedFeedAction::RestorePreview(p) => {
                return self
                    .restore_recycled_item_with_auth(
                        item_id,
                        &p.operation,
                        &p.occurrence_id,
                        &p.receipt_id,
                        true,
                        authorize_commit,
                    )
                    .await;
            }
            ParsedFeedAction::Restore(p) => {
                return self
                    .restore_recycled_item_with_auth(
                        item_id,
                        &p.operation,
                        &p.occurrence_id,
                        &p.receipt_id,
                        false,
                        authorize_commit,
                    )
                    .await;
            }
            ParsedFeedAction::Simple(_) => {}
        }

        let ParsedFeedAction::Simple(simple) = parsed else {
            unreachable!()
        };
        let item = self
            .db
            .get_rss_feed_item(item_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("rss item '{item_id}' not found")))?;
        let mut recycle_summary: Option<RecycleCommitSummary> = None;
        match simple.as_str() {
            "download" | "retry" | "queue" => {
                self.db.set_rss_item_status(item_id, "queued", None).await?;
                self.queue_notify.notify_one();
            }
            "skip" => {
                if let Ok(guard) = self.active_downloads.lock() {
                    if let Some((_, token)) = guard.get(item_id) {
                        token.cancel();
                    }
                }
                self.db
                    .set_rss_item_status(item_id, "skipped", Some("manual_skip"))
                    .await?;
            }
            "delete_file" => {
                authorize_commit().await?;
                if self
                    .active_downloads
                    .lock()
                    .is_ok_and(|guard| guard.contains_key(item_id))
                {
                    return Err(MonarrError::Policy(
                        "cannot delete RSS file while download is active".into(),
                    ));
                }
                if let Some(ref fp) = item.file_path {
                    let cfg = self.cfg.read().await.clone();
                    let feed = self.db.get_rss_feed(&item.feed_id).await?;
                    let root = self.effective_feed_root(&cfg, feed.as_ref()).await;
                    let summary = recycle_and_commit_feed_output(
                        &self.db,
                        &root,
                        FeedSource::Rss,
                        item_id,
                        fp,
                        item.media_file_id.as_deref(),
                        "manual_delete",
                    )
                    .await
                    .map_err(FeedRemovalError::into_error)?;
                    recycle_summary = Some(summary);
                } else {
                    return Err(MonarrError::Storage(
                        "RSS item has no recorded path, row retained".into(),
                    ));
                }
            }
            other => {
                return Err(MonarrError::Config(format!(
                    "unsupported rss item action '{other}'"
                )));
            }
        }
        let updated = self.db.get_rss_feed_item(item_id).await?;
        if let Some(summary) = recycle_summary {
            return Ok(json!({
                "ok": true,
                "item": updated,
                "recycle_operation_id": summary.recycle_operation_id,
                "occurrence_id": summary.occurrence_id,
                "receipt_id": summary.receipt_id,
                "catalog_item_id": summary.catalog_item_id,
                "media_file_id": summary.media_file_id,
                "revision_id": summary.revision_id,
                "sha256_hex": summary.sha256_hex,
                "stat_token": summary.stat_token,
                "recycled": summary,
            }));
        }
        Ok(json!({ "ok": true, "item": updated }))
    }

    pub async fn item_action(&self, item_id: &str, action: &str) -> Result<Value> {
        self.item_action_with_auth(item_id, action, || std::future::ready(Ok(())))
            .await
    }

    pub async fn poll_enabled_feeds(&self) -> Result<Value> {
        let _guard = self
            .poll_lock
            .try_lock()
            .map_err(|_| MonarrError::Policy("RSS poll already running".into()))?;
        poll_inventory(
            &self.db,
            PollInventory::Rss,
            &self.queue_notify,
            |id| async move { self.poll_feed_inner(&id, false, true).await },
        )
        .await
    }

    pub async fn poll_feed(&self, feed_id: &str, dry_run: bool) -> Result<Value> {
        self.poll_feed_inner(feed_id, dry_run, false).await
    }

    async fn poll_feed_inner(
        &self,
        feed_id: &str,
        dry_run: bool,
        enabled_only: bool,
    ) -> Result<Value> {
        let feed = self
            .db
            .get_rss_feed(feed_id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("rss feed '{feed_id}' not found")))?;

        if enabled_only && !feed.enabled {
            return Ok(json!({"disabled": true}));
        }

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
                    let safe_err = monarr_core::redact_embedded_urls(&e.to_string());
                    let _ = self
                        .db
                        .mark_rss_feed_polled(&feed.id, None, None, Some(&safe_err))
                        .await;
                }
                return Err(e);
            }
        };

        let (body, etag, last_modified) = match fetched {
            RssFetchOutcome::NotModified {
                etag,
                last_modified,
            } => {
                if !dry_run {
                    self.db
                        .mark_rss_feed_polled(
                            &feed.id,
                            etag.as_deref(),
                            last_modified.as_deref(),
                            None,
                        )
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
            let keep = max_keep.max(1) as usize;
            if items.len() > keep {
                let mut order: Vec<usize> = (0..items.len()).collect();
                order.sort_by(|&a, &b| items[b].published_at.cmp(&items[a].published_at));
                let mut keep_mask = vec![false; items.len()];
                for idx in order.into_iter().take(keep) {
                    keep_mask[idx] = true;
                }
                let mut i = 0usize;
                items.retain(|_| {
                    let k = keep_mask[i];
                    i += 1;
                    k
                });
            }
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
        let mut updated_enclosures = 0usize;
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
            let existing = self.db.get_rss_feed_item(&item_id).await?;
            let user_protected = existing.as_ref().is_some_and(|prev| {
                matches!(
                    prev.skip_reason.as_deref(),
                    Some("manual_skip" | "retention_pruned" | "manual_delete")
                )
            });
            let (url_for_upsert, allow_url_update) = if let Some(ref prev) = existing {
                if user_protected || prev.media_url == item.media_url {
                    (prev.media_url.clone(), false)
                } else {
                    let history = self.load_enclosure_history(&item_id).await;
                    let redacted_media_url = monarr_core::redact_url_secrets(&item.media_url);
                    let already_downloaded = history.iter().any(|h| {
                        (h.media_url == item.media_url || h.media_url == redacted_media_url)
                            && h.downloaded_bytes.is_some()
                    });
                    if already_downloaded || (prev.status == "downloaded" && status != "queued") {
                        (prev.media_url.clone(), false)
                    } else {
                        (item.media_url.clone(), true)
                    }
                }
            } else {
                (item.media_url.clone(), false)
            };
            let inserted = self
                .db
                .upsert_rss_feed_item_discovered(&NewRssFeedItemInput {
                    id: item_id.clone(),
                    feed_id: feed.id.clone(),
                    item_guid: guid,
                    title: item.title.clone(),
                    media_url: url_for_upsert,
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
            } else if let Some(prev) = existing {
                if allow_url_update {
                    // Cancel any in-flight download for the old URL before clearing partial state.
                    if let Ok(guard) = self.active_downloads.lock() {
                        if let Some((_, token)) = guard.get(&item_id) {
                            token.cancel();
                        }
                    }
                    let _ = self.clear_partial_enclosure_state(&item_id).await;
                    if status == "queued" && prev.status != "queued" {
                        self.db
                            .set_rss_item_status(&item_id, "queued", None)
                            .await?;
                        queued += 1;
                        updated_enclosures += 1;
                    }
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
            "updated_enclosures": updated_enclosures,
        }))
    }

    async fn fetch_feed_xml(
        &self,
        url: &str,
        etag: Option<&str>,
        last_modified: Option<&str>,
    ) -> Result<RssFetchOutcome> {
        self.validate_url_and_resolved_ips(url).await?;
        let (policy, max_redirects) = if self.allow_loopback_in_tests() {
            (IpScopePolicy::AllowPrivateButBlockMetadata, 0)
        } else {
            (IpScopePolicy::PublicOnly, MAX_SSRF_REDIRECT_HOPS)
        };
        let resp = send_with_ssrf_redirects_with_policy(
            HttpClientPool::shared(),
            reqwest::Method::GET,
            url,
            policy,
            false,
            max_redirects,
            |mut req, same_origin| {
                if same_origin {
                    if let Some(e) = etag {
                        req = req.header(IF_NONE_MATCH, e);
                    }
                    if let Some(lm) = last_modified {
                        req = req.header(IF_MODIFIED_SINCE, lm);
                    }
                }
                req
            },
        )
        .await?;
        let status = resp.status();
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
        if status == reqwest::StatusCode::NOT_MODIFIED {
            return Ok(RssFetchOutcome::NotModified {
                etag: next_etag,
                last_modified: next_lm,
            });
        }
        if !status.is_success() {
            return Err(MonarrError::Network(format!(
                "rss feed returned HTTP {status}"
            )));
        }
        let bytes = read_bounded_bytes(resp, MAX_RSS_BODY_BYTES).await?;
        Ok(RssFetchOutcome::Fetched {
            body: String::from_utf8_lossy(&bytes).into_owned(),
            etag: next_etag,
            last_modified: next_lm,
        })
    }

    /// Wake the RSS enclosure download worker to process queued work.
    pub fn wake_download_queue(&self) {
        self.queue_notify.notify_one();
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
                    let safe_err = monarr_core::redact_embedded_urls(&e.to_string());
                    warn!(item_id = %item.id, error = %safe_err, "rss enclosure download failed");
                    if self
                        .db
                        .get_rss_feed_item(&item.id)
                        .await
                        .ok()
                        .flatten()
                        .is_some_and(|row| row.status == "downloading")
                    {
                        let _ = self
                            .db
                            .mark_rss_download_failed(&item.id, &item.media_url, &safe_err)
                            .await;
                    }
                }
            }
        }
        Ok(json!({
            "processed": processed,
            "succeeded": succeeded,
            "failed": failed,
        }))
    }

    async fn collect_recycle_roots(&self) -> Vec<PathBuf> {
        let mut roots = vec![self.cfg.read().await.root_path.clone()];
        if let Ok(extra) = self
            .db
            .with_conn(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT DISTINCT output_root FROM rss_feeds
                         WHERE output_root IS NOT NULL AND length(trim(output_root)) > 0",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map([], |r| r.get::<_, String>(0))
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut out = Vec::new();
                for r in rows {
                    out.push(PathBuf::from(
                        r.map_err(|e| MonarrError::Database(e.to_string()))?,
                    ));
                }
                Ok(out)
            })
            .await
        {
            for p in extra {
                if !roots.contains(&p) {
                    roots.push(p);
                }
            }
        }
        roots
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
        let dl_cancel = CancellationToken::new();
        if let Ok(mut guard) = self.active_downloads.lock() {
            guard.insert(item.id.clone(), (item.feed_id.clone(), dl_cancel.clone()));
        }
        let _active_guard = RssActiveDownloadGuard {
            active: Arc::clone(&self.active_downloads),
            item_id: item.id.clone(),
        };

        let cfg = self.cfg.read().await.clone();
        let feed = self.db.get_rss_feed(&item.feed_id).await?;
        if feed.is_none() || dl_cancel.is_cancelled() {
            return Err(MonarrError::Policy(
                "rss feed revoked before download".into(),
            ));
        }
        let root = self.effective_feed_root(&cfg, feed.as_ref()).await;
        presets::validate_output_root(&cfg, &root, &[])?;

        // Reconcile any existing durable RSS publication receipt before touching HTTP so
        // interrupted placed/unretired items finish cleanly with 0 re-downloads.
        let existing_receipt_key = rss_publication_key(&item.id);
        if let Some(existing_val) = self.db.get_kv(&existing_receipt_key).await? {
            if !existing_val.is_null() {
                let receipt: RssPublicationReceipt =
                    serde_json::from_value(existing_val.clone())
                        .map_err(|e| MonarrError::Policy(format!("corrupt rss receipt: {e}")))?;
                if receipt.item_id != item.id || receipt.feed_id != item.feed_id {
                    return Err(MonarrError::Policy(
                        "rss publication receipt identity mismatch".into(),
                    ));
                }
                if receipt.media_url == item.media_url {
                    return self
                        .recover_rss_receipt(
                            &existing_receipt_key,
                            &existing_val,
                            receipt,
                            Some(item),
                        )
                        .await;
                }
                if receipt.committed && receipt.retire {
                    return Err(MonarrError::Policy(
                        "unretired prior rss publication receipt must finish before URL change"
                            .into(),
                    ));
                }
                if let Some(ref prep) = receipt.prepared {
                    if !receipt.committed {
                        let _ = prep.discard_uncommitted();
                    }
                }
                self.delete_rss_receipt_kv(&existing_receipt_key).await?;
            }
        }

        self.validate_url_and_resolved_ips(&item.media_url).await?;

        let staging_dir = root.join(".staging");
        let part_path = staging_dir.join(format!("rss-{}.part", sanitize_path_segment(&item.id)));
        check_no_symlink_under_root(&root, &part_path)?;
        tokio::fs::create_dir_all(&staging_dir)
            .await
            .map_err(|e| MonarrError::Storage(format!("failed creating rss staging dir: {e}")))?;

        let mut setup = self
            .prepare_enclosure_stream(item, &part_path, cfg.rss_max_enclosure_bytes)
            .await?;
        let total_bytes = setup.total_bytes;
        if let Some(expected) = total_bytes {
            if expected > cfg.rss_max_enclosure_bytes {
                let _ = tokio::fs::remove_file(&part_path).await;
                let _ = self.clear_partial_enclosure_state(&item.id).await;
                return Err(MonarrError::Policy(format!(
                    "rss enclosure size {} exceeds max cap {}",
                    expected, cfg.rss_max_enclosure_bytes
                )));
            }
        }

        let mut downloaded = setup.resume_offset;
        let initial_pct = total_bytes
            .filter(|t| *t > 0)
            .map(|t| ((downloaded as f64 / t as f64) * 100.0).clamp(0.0, 100.0) as f32)
            .or(Some(0.0));
        self.events.publish(MonarrEvent::FeedDownloadProgress {
            source_kind: "rss".into(),
            item_id: item.id.clone(),
            channel_id: Some(item.feed_id.clone()),
            title: item.title.clone(),
            stage: "downloading".into(),
            percent: initial_pct,
            downloaded_bytes: downloaded,
            total_bytes,
            speed_bps: None,
            eta_secs: None,
            at: Utc::now(),
        });

        let mut file = if setup.resume_offset > 0 {
            tokio::fs::OpenOptions::new()
                .write(true)
                .append(true)
                .open(&part_path)
                .await
                .map_err(|e| {
                    MonarrError::Storage(format!("failed opening part file for resume: {e}"))
                })?
        } else {
            tokio::fs::File::create(&part_path)
                .await
                .map_err(|e| MonarrError::Storage(format!("failed creating part file: {e}")))?
        };
        let mut received_this_response = 0u64;
        let started = Instant::now();
        let mut last_emit = Instant::now() - Duration::from_secs(2);

        loop {
            let chunk = tokio::select! {
                biased;
                _ = dl_cancel.cancelled() => {
                    drop(file);
                    let _ = tokio::fs::remove_file(&part_path).await;
                    let _ = self.clear_partial_enclosure_state(&item.id).await;
                    return Err(MonarrError::Policy(
                        "rss download cancelled due to feed or item revocation".into(),
                    ));
                }
                next = setup.resp.chunk() => match next {
                    Ok(Some(c)) => c,
                    Ok(None) => break,
                    Err(e) => {
                        let _ = file.flush().await;
                        drop(file);
                        self.persist_or_discard_partial(
                            &item.id,
                            &item.media_url,
                            setup.etag.as_deref(),
                            setup.last_modified.as_deref(),
                            downloaded,
                            total_bytes,
                            &part_path,
                        )
                        .await;
                        return Err(MonarrError::Network(format!(
                            "rss enclosure stream error: {}",
                            monarr_kernel::http::redact_error(&e)
                        )));
                    }
                }
            };
            downloaded += chunk.len() as u64;
            received_this_response += chunk.len() as u64;
            if downloaded > cfg.rss_max_enclosure_bytes {
                drop(file);
                let _ = tokio::fs::remove_file(&part_path).await;
                let _ = self.clear_partial_enclosure_state(&item.id).await;
                return Err(MonarrError::Policy(format!(
                    "rss enclosure exceeded max size ({downloaded} > {})",
                    cfg.rss_max_enclosure_bytes
                )));
            }
            for sub in chunk.chunks(RSS_DOWNLOAD_CHUNK_BYTES) {
                if let Err(e) = file.write_all(sub).await {
                    drop(file);
                    let _ = tokio::fs::remove_file(&part_path).await;
                    let _ = self.clear_partial_enclosure_state(&item.id).await;
                    return Err(MonarrError::Storage(format!(
                        "failed writing rss chunk: {e}"
                    )));
                }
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

        if let Some(expected_len) = setup.expected_response_bytes {
            if received_this_response != expected_len {
                self.persist_or_discard_partial(
                    &item.id,
                    &item.media_url,
                    setup.etag.as_deref(),
                    setup.last_modified.as_deref(),
                    downloaded,
                    total_bytes,
                    &part_path,
                )
                .await;
                return Err(MonarrError::Network(format!(
                    "rss enclosure truncated ({received_this_response} != {expected_len} bytes)"
                )));
            }
        }

        if dl_cancel.is_cancelled() || self.db.get_rss_feed(&item.feed_id).await?.is_none() {
            let _ = tokio::fs::remove_file(&part_path).await;
            return Err(MonarrError::Policy(
                "rss feed deleted or download revoked before publication".into(),
            ));
        }
        match self.db.get_rss_feed_item(&item.id).await? {
            Some(latest)
                if latest.media_url == item.media_url && latest.status == "downloading" => {}
            Some(latest) if latest.media_url != item.media_url => {
                let _ = tokio::fs::remove_file(&part_path).await;
                let _ = self.clear_partial_enclosure_state(&item.id).await;
                return Err(MonarrError::Policy(
                    "rss enclosure URL changed during download".into(),
                ));
            }
            _ => {
                let _ = tokio::fs::remove_file(&part_path).await;
                return Err(MonarrError::Policy(
                    "rss item revoked or skipped before publication".into(),
                ));
            }
        }
        let _ = self.clear_partial_enclosure_state(&item.id).await;

        if downloaded == 0 {
            let _ = tokio::fs::remove_file(&part_path).await;
            return Err(MonarrError::Storage(
                "rss enclosure downloaded 0 bytes".into(),
            ));
        }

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
        let base_dest_path = presets::render_output_path(&spec, &ctx)?;

        let expected_catalog_item_id = feed
            .as_ref()
            .and_then(|f| f.catalog_item_id.clone())
            .unwrap_or_else(|| format!("rss-feed-{}", item.feed_id));
        let part_for_hash = part_path.clone();
        let (part_identity, payload_sha256) = blocking_storage(move || {
            let identity = StorageEngine::inspect_file(&part_for_hash)?;
            let digest = sha256_file(&part_for_hash)?;
            Ok((identity, digest))
        })
        .await?;
        let dest_target = self
            .resolve_unique_dest_path(
                &root,
                &base_dest_path,
                &item.media_url,
                &payload_sha256,
                &item.id,
                &expected_catalog_item_id,
            )
            .await?;
        let catalog_item_id = self
            .ensure_catalog_item_for_feed(&root, feed.as_ref(), &feed_title, &item.feed_id)
            .await?;
        let receipt_key = rss_publication_key(&item.id);
        let mut generated_media_file_id = Uuid::new_v4().to_string();
        if let PublishTarget::AlreadyPublished(ref existing_dest) = dest_target {
            let dest_s = existing_dest.to_string_lossy().into_owned();
            let cat_s = catalog_item_id.clone();
            let sha_bytes = payload_sha256.clone();
            if let Some(existing_id) = self
                .db
                .with_conn(move |conn| {
                    conn.query_row(
                        "SELECT f.id FROM media_files f
                         JOIN media_file_revisions r ON r.media_file_id = f.id
                         WHERE f.path = ?1 AND f.catalog_item_id = ?2 AND r.sha256 = ?3
                         LIMIT 1",
                        params![dest_s, cat_s, sha_bytes],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(e.to_string()))
                })
                .await?
            {
                generated_media_file_id = existing_id;
            }
        }
        let payload_sha_hex = hex::encode(&payload_sha256);
        let policy_rev = rss_feed_policy_revision(feed.as_ref(), &item.feed_id);

        let (dest_path, prepared_receipt, receipt_val) = match dest_target {
            PublishTarget::New(dest_path) => {
                let src = part_path.clone();
                let dst = dest_path.clone();
                let root_owned = root.clone();
                let permit = self.db.acquire_byte_verify_permit(true).await?;
                let prep = blocking_storage(move || {
                    let _permit = permit;
                    let roots = std::slice::from_ref(&root_owned);
                    PreparedFile::prepare(
                        &src,
                        &dst,
                        &part_identity,
                        ImportMode::Move,
                        roots,
                        roots,
                    )
                })
                .await?;
                let storage_receipt = prep.to_receipt(
                    PublicationMode::Move,
                    Some(catalog_item_id.clone()),
                    Some(policy_rev.clone()),
                    Some(format!("{}:{}", item.feed_id, item.id)),
                );
                let receipt = RssPublicationReceipt {
                    prepared: Some(prep.clone()),
                    publication_receipt: Some(storage_receipt),
                    sha256: payload_sha_hex.clone(),
                    destination: dest_path.clone(),
                    source: part_path.clone(),
                    item_id: item.id.clone(),
                    feed_id: item.feed_id.clone(),
                    media_url: item.media_url.clone(),
                    owner_id: catalog_item_id.clone(),
                    file_id: generated_media_file_id.clone(),
                    root_path: root.clone(),
                    policy_revision: policy_rev.clone(),
                    committed: false,
                    retire: false,
                };
                let pending_val = serde_json::to_value(&receipt)
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                if let Err(e) = self
                    .db
                    .reserve_publication_effect(
                        &receipt_key,
                        &pending_val,
                        Some(&generated_media_file_id),
                    )
                    .await
                {
                    let _ = prep.discard_uncommitted();
                    return Err(e);
                }
                self.db.check_recovery_claim().await?;
                let root_owned = root.clone();
                let prep_pub = prep.clone();
                let permit = self.db.acquire_byte_verify_permit(true).await?;
                if let Err(e) = blocking_storage(move || {
                    let _permit = permit;
                    let roots = std::slice::from_ref(&root_owned);
                    prep_pub.publish_checked(roots, roots, || Ok(()))?;
                    prep_pub.verify_bytes()
                })
                .await
                {
                    let root_rb = root.clone();
                    let prep_rb = prep.clone();
                    let _ = blocking_storage(move || {
                        let roots = std::slice::from_ref(&root_rb);
                        prep_rb.rollback_uncommitted(roots)
                    })
                    .await;
                    let _ = self.delete_uncommitted_rss_receipt_kv(&receipt_key).await;
                    return Err(e);
                }
                (dest_path, Some(prep), pending_val)
            }
            PublishTarget::AlreadyPublished(dest_path) => {
                let receipt = RssPublicationReceipt {
                    prepared: None,
                    publication_receipt: None,
                    sha256: payload_sha_hex.clone(),
                    destination: dest_path.clone(),
                    source: part_path.clone(),
                    item_id: item.id.clone(),
                    feed_id: item.feed_id.clone(),
                    media_url: item.media_url.clone(),
                    owner_id: catalog_item_id.clone(),
                    file_id: generated_media_file_id.clone(),
                    root_path: root.clone(),
                    policy_revision: policy_rev.clone(),
                    committed: false,
                    retire: false,
                };
                let pending_val = serde_json::to_value(&receipt)
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                self.db
                    .reserve_publication_effect(
                        &receipt_key,
                        &pending_val,
                        Some(&generated_media_file_id),
                    )
                    .await?;
                self.db.check_recovery_claim().await?;
                let dst_check = dest_path.clone();
                let expected_bytes = payload_sha256.clone();
                blocking_storage(move || {
                    if sha256_file(&dst_check)? != expected_bytes {
                        return Err(MonarrError::Storage(
                            "rss already-published destination digest mismatch".into(),
                        ));
                    }
                    Ok(())
                })
                .await?;
                (dest_path, None, pending_val)
            }
        };

        self.finalize_rss_publication_bundle(
            item,
            feed.as_ref(),
            &root,
            &receipt_key,
            &receipt_val,
            &catalog_item_id,
            &generated_media_file_id,
            &part_path,
            &dest_path,
            downloaded,
            &payload_sha_hex,
            &policy_rev,
            prepared_receipt.as_ref(),
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn finalize_rss_publication_bundle(
        &self,
        item: &RssFeedItemRow,
        feed: Option<&RssFeedRow>,
        root: &Path,
        receipt_key: &str,
        receipt_val: &Value,
        catalog_item_id: &str,
        file_id: &str,
        source_path: &Path,
        dest_path: &Path,
        downloaded: u64,
        payload_sha_hex: &str,
        policy_rev: &str,
        prepared_receipt: Option<&PreparedFile>,
    ) -> Result<()> {
        let dest_for_stat = dest_path.to_path_buf();
        let (dev, ino) = blocking_storage(move || Ok(stat_dev_ino_rss(&dest_for_stat))).await?;
        let now = Utc::now();
        let media_file = MediaFileEntry {
            id: file_id.to_string(),
            catalog_item_id: catalog_item_id.to_string(),
            path: dest_path.to_path_buf(),
            size_bytes: downloaded,
            dev,
            ino,
            quality_label: "rss".to_string(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        };
        let event = MonarrEvent::FileImported {
            catalog_item_id: catalog_item_id.to_string(),
            kind: MediaKind::ChannelFeed,
            source_path: source_path.to_path_buf(),
            dest_path: dest_path.to_path_buf(),
            hardlinked: false,
            media_file_id: Some(file_id.to_string()),
            is_upgrade: false,
            quality_label: Some("rss".to_string()),
            release_group: None,
            custom_format_score: None,
            season: None,
            episode: None,
            at: now,
        };
        let _medium_permit = self.admission.acquire(AdmissionKind::DiskProbe).await.ok();
        let required_jobs = build_rss_required_jobs(
            catalog_item_id,
            file_id,
            dest_path,
            feed,
            payload_sha_hex,
            policy_rev,
            now,
        );
        let claim = self.db.scoped_claim();
        self.db
            .commit_rss_publication_bundle(
                receipt_key,
                receipt_val,
                &item.id,
                &item.feed_id,
                &item.media_url,
                &media_file,
                &event,
                &required_jobs,
                claim.as_ref(),
            )
            .await?;

        let _ = self
            .record_enclosure_history(
                &item.id,
                EnclosureHistoryEntry {
                    media_url: item.media_url.clone(),
                    expected_bytes: item.expected_bytes,
                    mime_type: item.mime_type.clone(),
                    downloaded_bytes: Some(downloaded),
                    recorded_at: Utc::now(),
                },
            )
            .await;

        // Emit completion and import events strictly after the single atomic DB tx commits.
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
        self.events.publish(event);

        self.retire_rss_source_and_receipt(receipt_key, root, source_path, prepared_receipt)
            .await?;
        Ok(())
    }

    async fn retire_rss_source_and_receipt(
        &self,
        receipt_key: &str,
        root: &Path,
        source_path: &Path,
        prepared_receipt: Option<&PreparedFile>,
    ) -> Result<()> {
        if let Some(prep) = prepared_receipt.cloned() {
            let root_owned = root.to_path_buf();
            let permit = self.db.acquire_byte_verify_permit(true).await?;
            blocking_storage(move || {
                let _permit = permit;
                let roots = std::slice::from_ref(&root_owned);
                prep.retire_original(roots, roots)
            })
            .await?;
        } else if tokio::fs::try_exists(source_path).await.unwrap_or(false) {
            let _ = tokio::fs::remove_file(source_path).await;
        }
        let _ = self
            .db
            .mark_publication_receipt_retired(receipt_key)
            .await?;
        self.delete_rss_receipt_kv(receipt_key).await?;
        Ok(())
    }

    async fn delete_uncommitted_rss_receipt_kv(&self, receipt_key: &str) -> Result<()> {
        let key = receipt_key.to_string();
        self.db
            .with_conn(move |conn| {
                conn.execute(
                    "DELETE FROM kv_settings
                     WHERE key = ?1
                       AND COALESCE(json_extract(value_json, '$.committed'), 0) = 0",
                    params![key],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
    }

    async fn delete_rss_receipt_kv(&self, receipt_key: &str) -> Result<()> {
        let key = receipt_key.to_string();
        self.db
            .with_conn(move |conn| {
                conn.execute("DELETE FROM kv_settings WHERE key = ?1", params![key])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
    }

    async fn recover_rss_receipt(
        &self,
        receipt_key: &str,
        receipt_val: &Value,
        receipt: RssPublicationReceipt,
        known_item: Option<&RssFeedItemRow>,
    ) -> Result<()> {
        let cfg = self.cfg.read().await.clone();
        presets::validate_output_root(&cfg, &receipt.root_path, &[])?;
        self.db.check_recovery_claim().await?;

        let storage_receipt_opt = receipt.to_storage_receipt()?;
        let root_owned = receipt.root_path.clone();
        let expected_sha = receipt.sha256.clone();
        let dest_owned = receipt.destination.clone();
        let permit = self.db.acquire_byte_verify_permit(true).await?;
        blocking_storage(move || {
            let _permit = permit;
            let roots = std::slice::from_ref(&root_owned);
            if let Some(ref sr) = storage_receipt_opt {
                sr.validate_paths(roots, roots)?;
                let verified_prep = PreparedFile::from_receipt(sr, roots, roots)?;
                if sr.committed || verified_prep.destination.try_exists().unwrap_or(false) {
                    sr.recover_placed(roots, roots, || Ok(()))?;
                } else {
                    verified_prep.verify_placed_or_recover(roots, roots, || Ok(()))?;
                }
            } else {
                check_no_symlink_under_root(&root_owned, &dest_owned)?;
                let actual = hex::encode(sha256_file(&dest_owned)?);
                if actual != expected_sha {
                    return Err(MonarrError::Storage(
                        "rss placed destination bytes changed before commit".into(),
                    ));
                }
            }
            Ok(())
        })
        .await?;

        if receipt.committed {
            let mf = self
                .db
                .verified_media_file(&receipt.file_id)
                .await?
                .ok_or_else(|| {
                    MonarrError::Policy("committed rss publication media_file missing".into())
                })?;
            if mf.catalog_item_id != receipt.owner_id || mf.path != receipt.destination {
                return Err(MonarrError::Policy(
                    "committed rss publication owner or path mismatch".into(),
                ));
            }
            if receipt.retire {
                self.retire_rss_source_and_receipt(
                    receipt_key,
                    &receipt.root_path,
                    &receipt.source,
                    receipt.prepared.as_ref(),
                )
                .await?;
            } else {
                self.delete_rss_receipt_kv(receipt_key).await?;
            }
            return Ok(());
        }

        let item = match known_item {
            Some(row) => row.clone(),
            None => self
                .db
                .get_rss_feed_item(&receipt.item_id)
                .await?
                .ok_or_else(|| MonarrError::NotFound(format!("rss item '{}'", receipt.item_id)))?,
        };
        if item.media_url != receipt.media_url {
            return Err(MonarrError::Policy(
                "rss publication receipt url no longer matches item".into(),
            ));
        }
        if !self
            .db
            .claim_rss_publication_recovery(&item.id, &receipt.media_url)
            .await?
        {
            return Err(MonarrError::Policy(
                "rss item cannot be recovered in current state".into(),
            ));
        }
        let feed = self.db.get_rss_feed(&receipt.feed_id).await?;
        let dest_len = tokio::fs::metadata(&receipt.destination)
            .await
            .map_err(|e| MonarrError::Storage(e.to_string()))?
            .len();
        let policy_rev = if receipt.policy_revision.is_empty() {
            rss_feed_policy_revision(feed.as_ref(), &receipt.feed_id)
        } else {
            receipt.policy_revision.clone()
        };

        self.finalize_rss_publication_bundle(
            &item,
            feed.as_ref(),
            &receipt.root_path,
            receipt_key,
            receipt_val,
            &receipt.owner_id,
            &receipt.file_id,
            &receipt.source,
            &receipt.destination,
            dest_len,
            &receipt.sha256,
            &policy_rev,
            receipt.prepared.as_ref(),
        )
        .await
    }

    /// Reconcile any pending/unretired durable RSS publication receipts on startup
    /// or reopen without re-downloading when verified bytes exist on disk.
    pub async fn reconcile_pending_publications(&self) -> Result<usize> {
        let pending = self
            .db
            .pending_publication_receipts(RSS_PUBLICATION_KEY_PREFIX)
            .await?;
        let mut recovered = 0usize;
        let mut failures: Vec<String> = Vec::new();
        for (key, val) in pending {
            let receipt: RssPublicationReceipt = match serde_json::from_value(val.clone()) {
                Ok(r) => r,
                Err(e) => {
                    let safe_err = monarr_core::redact_embedded_urls(&e.to_string());
                    warn!(key = %key, error = %safe_err, "skipping corrupt rss publication receipt");
                    failures.push(format!("{key}: corrupt receipt ({safe_err})"));
                    continue;
                }
            };
            match self.recover_rss_receipt(&key, &val, receipt, None).await {
                Ok(()) => recovered += 1,
                Err(e) => {
                    let safe_err = monarr_core::redact_embedded_urls(&e.to_string());
                    warn!(key = %key, error = %safe_err, "failed reconciling rss publication receipt; continuing");
                    failures.push(format!("{key}: {safe_err}"));
                }
            }
        }
        if !failures.is_empty() {
            return Err(MonarrError::Storage(format!(
                "rss publication reconciliation failed for {} receipt(s) after recovering {recovered}: {}",
                failures.len(),
                failures.join("; ")
            )));
        }
        Ok(recovered)
    }

    async fn resolve_unique_dest_path(
        &self,
        root: &Path,
        base_dest_path: &Path,
        media_url: &str,
        payload_sha256: &[u8],
        item_id: &str,
        expected_catalog_item_id: &str,
    ) -> Result<PublishTarget> {
        let mut hasher = Sha256::new();
        hasher.update(media_url.as_bytes());
        hasher.update(b"\0");
        hasher.update(payload_sha256);
        let id_hex = hex::encode(hasher.finalize());
        let short_id = &id_hex[..8];

        let parent = base_dest_path
            .parent()
            .ok_or_else(|| MonarrError::Storage("rss destination path has no parent".into()))?;
        let stem = base_dest_path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| MonarrError::Storage("rss destination path has no stem".into()))?;
        let ext = base_dest_path.extension().and_then(|e| e.to_str());

        for idx in 0..=64usize {
            let candidate = if idx == 0 {
                base_dest_path.to_path_buf()
            } else {
                let file_name = match (idx, ext) {
                    (1, Some(e)) => format!("{stem}-{short_id}.{e}"),
                    (1, None) => format!("{stem}-{short_id}"),
                    (n, Some(e)) => format!("{stem}-{short_id}-{n}.{e}"),
                    (n, None) => format!("{stem}-{short_id}-{n}"),
                };
                parent.join(file_name)
            };

            let root_owned = root.to_path_buf();
            let cand_owned = candidate.clone();
            let sha_owned = payload_sha256.to_vec();
            let disk_state = blocking_storage(move || {
                check_no_symlink_under_root(&root_owned, &cand_owned)?;
                inspect_candidate_on_disk(&cand_owned, &sha_owned)
            })
            .await?;

            let cand_str = candidate.to_string_lossy().into_owned();
            let item_id_owned = item_id.to_string();
            let (mf_row, other_rss) = self
                .db
                .with_conn(move |conn| {
                    let mf: Option<(String, String, Option<Vec<u8>>)> = conn
                        .query_row(
                            "SELECT f.id, f.catalog_item_id, r.sha256
                             FROM media_files f
                             LEFT JOIN media_file_revisions r ON r.media_file_id = f.id
                             WHERE f.path = ?1",
                            params![cand_str],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )
                        .optional()
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    let other_rss: bool = conn
                        .query_row(
                            "SELECT EXISTS(
                                SELECT 1 FROM rss_feed_items
                                WHERE file_path = ?1 AND id != ?2 AND status != 'deleted'
                            )",
                            params![cand_str, item_id_owned],
                            |r| r.get(0),
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok((mf, other_rss))
                })
                .await?;

            match disk_state {
                CandidateDiskState::Free => {
                    if mf_row.is_none() && !other_rss {
                        return Ok(PublishTarget::New(candidate));
                    }
                }
                CandidateDiskState::SamePayload => {
                    let db_ok = !other_rss
                        && mf_row.as_ref().is_none_or(|(_, cat_id, rev_sha)| {
                            cat_id == expected_catalog_item_id
                                && rev_sha.as_deref() == Some(payload_sha256)
                        });
                    if db_ok {
                        return Ok(PublishTarget::AlreadyPublished(candidate));
                    }
                }
                CandidateDiskState::Occupied => {}
            }
        }

        Err(MonarrError::Storage(
            "exhausted deterministic rss destination path candidates".into(),
        ))
    }

    async fn load_partial_enclosure_state(&self, item_id: &str) -> Option<PartialEnclosureState> {
        let key = format!("rss.enclosure.partial.v1.{item_id}");
        self.db
            .get_kv(&key)
            .await
            .ok()
            .flatten()
            .filter(|v| !v.is_null())
            .and_then(|v| serde_json::from_value::<PartialEnclosureState>(v).ok())
    }

    async fn save_partial_enclosure_state(
        &self,
        item_id: &str,
        state: &PartialEnclosureState,
    ) -> Result<()> {
        let key = format!("rss.enclosure.partial.v1.{item_id}");
        self.db.set_kv(&key, &json!(state)).await
    }

    async fn clear_partial_enclosure_state(&self, item_id: &str) -> Result<()> {
        let key = format!("rss.enclosure.partial.v1.{item_id}");
        self.db
            .with_conn(move |conn| {
                conn.execute("DELETE FROM kv_settings WHERE key = ?1", params![key])
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
    }

    async fn valid_partial_resume(
        &self,
        item_id: &str,
        media_url: &str,
        part_path: &Path,
        max_enclosure_bytes: u64,
    ) -> Option<PartialEnclosureState> {
        if let Some(state) = self.load_partial_enclosure_state(item_id).await {
            let has_validator = state.etag.is_some() || state.last_modified.is_some();
            let redacted_media_url = monarr_core::redact_url_secrets(media_url);
            if (state.media_url == media_url || state.media_url == redacted_media_url)
                && has_validator
                && state.bytes_written > 0
                && state.bytes_written <= max_enclosure_bytes
            {
                if let Ok(meta) = tokio::fs::metadata(part_path).await {
                    if meta.is_file() && meta.len() == state.bytes_written {
                        let digest_ok = match state.partial_sha256.as_deref() {
                            Some(expected_hex) => {
                                let part_owned = part_path.to_path_buf();
                                blocking_storage(move || sha256_file(&part_owned))
                                    .await
                                    .ok()
                                    .is_some_and(|d| hex::encode(d) == expected_hex)
                            }
                            None => true,
                        };
                        if digest_ok {
                            return Some(state);
                        }
                    }
                }
            }
        }
        let _ = tokio::fs::remove_file(part_path).await;
        let _ = self.clear_partial_enclosure_state(item_id).await;
        None
    }

    #[allow(clippy::too_many_arguments)]
    async fn persist_or_discard_partial(
        &self,
        item_id: &str,
        media_url: &str,
        etag: Option<&str>,
        last_modified: Option<&str>,
        bytes_written: u64,
        expected_total_bytes: Option<u64>,
        part_path: &Path,
    ) {
        if bytes_written > 0 && (etag.is_some() || last_modified.is_some()) {
            let part_owned = part_path.to_path_buf();
            let partial_sha256 = blocking_storage(move || sha256_file(&part_owned))
                .await
                .ok()
                .map(hex::encode);
            if partial_sha256.is_none() {
                let _ = tokio::fs::remove_file(part_path).await;
                let _ = self.clear_partial_enclosure_state(item_id).await;
                return;
            }
            let state = PartialEnclosureState {
                media_url: monarr_core::redact_url_secrets(media_url),
                etag: etag.map(str::to_string),
                last_modified: last_modified.map(str::to_string),
                bytes_written,
                expected_total_bytes,
                partial_sha256,
                updated_at: Utc::now(),
            };
            let _ = self.save_partial_enclosure_state(item_id, &state).await;
        } else {
            let _ = tokio::fs::remove_file(part_path).await;
            let _ = self.clear_partial_enclosure_state(item_id).await;
        }
    }

    async fn prepare_enclosure_stream(
        &self,
        item: &RssFeedItemRow,
        part_path: &Path,
        max_enclosure_bytes: u64,
    ) -> Result<EnclosureStreamSetup> {
        let (policy, max_redirects) = if self.allow_loopback_in_tests() {
            (IpScopePolicy::AllowPrivateButBlockMetadata, 0)
        } else {
            (IpScopePolicy::PublicOnly, MAX_SSRF_REDIRECT_HOPS)
        };

        let mut resume = self
            .valid_partial_resume(&item.id, &item.media_url, part_path, max_enclosure_bytes)
            .await;

        for attempt in 0..2 {
            let resume_req = resume.as_ref().and_then(|s| {
                s.etag
                    .as_deref()
                    .or(s.last_modified.as_deref())
                    .map(|v| (s.bytes_written, v.to_string()))
            });
            let resp = send_with_ssrf_redirects_with_policy(
                HttpClientPool::shared(),
                reqwest::Method::GET,
                &item.media_url,
                policy,
                true,
                max_redirects,
                |mut req, same_origin| {
                    // Send Range/If-Range only to the originating origin so validators and byte
                    // offsets are not forwarded across redirects; cross-origin 200 OK resets cleanly
                    // to resume_offset=0 below.
                    if same_origin {
                        if let Some((offset, ref validator)) = resume_req {
                            req = req.header(RANGE, format!("bytes={offset}-"));
                            req = req.header(IF_RANGE, validator.as_str());
                        }
                    }
                    req
                },
            )
            .await?;

            let resp_etag = resp
                .headers()
                .get(ETAG)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let resp_lm = resp
                .headers()
                .get(LAST_MODIFIED)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            let status = resp.status();

            if status == reqwest::StatusCode::RANGE_NOT_SATISFIABLE
                && resume.is_some()
                && attempt == 0
            {
                drop(resp);
                let _ = tokio::fs::remove_file(part_path).await;
                let _ = self.clear_partial_enclosure_state(&item.id).await;
                resume = None;
                continue;
            }

            if status == reqwest::StatusCode::PARTIAL_CONTENT {
                let parsed_cr = resp
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_content_range);
                let valid_resume = resume.as_ref().filter(|state| {
                    let validator_ok = if let Some(ref pinned_etag) = state.etag {
                        resp_etag.as_deref() == Some(pinned_etag.as_str())
                    } else if let Some(ref pinned_lm) = state.last_modified {
                        resp_lm.as_deref() == Some(pinned_lm.as_str())
                    } else {
                        false
                    };
                    let range_ok = parsed_cr.is_some_and(|(start, end, total)| {
                        start == state.bytes_written
                            && total.is_none_or(|t| end < t)
                            && match (state.expected_total_bytes, total) {
                                (Some(exp), Some(t)) => exp == t,
                                _ => true,
                            }
                    });
                    validator_ok && range_ok
                });

                if let Some(state) = valid_resume {
                    let expected_response_bytes = resp
                        .content_length()
                        .or_else(|| parsed_cr.map(|(s, e, _)| e - s + 1));
                    let total_bytes = parsed_cr
                        .and_then(|(_, _, t)| t)
                        .or_else(|| resp.content_length().map(|cl| state.bytes_written + cl))
                        .or(item.expected_bytes);
                    return Ok(EnclosureStreamSetup {
                        resp,
                        resume_offset: state.bytes_written,
                        etag: resp_etag.or_else(|| state.etag.clone()),
                        last_modified: resp_lm.or_else(|| state.last_modified.clone()),
                        total_bytes,
                        expected_response_bytes,
                    });
                }

                drop(resp);
                let _ = tokio::fs::remove_file(part_path).await;
                let _ = self.clear_partial_enclosure_state(&item.id).await;
                if attempt == 0 {
                    resume = None;
                    continue;
                }
                return Err(MonarrError::Network(
                    "rss enclosure returned incompatible 206 partial content".into(),
                ));
            }

            if status.is_success() {
                let _ = self.clear_partial_enclosure_state(&item.id).await;
                let expected_response_bytes = resp.content_length();
                let total_bytes = expected_response_bytes.or(item.expected_bytes);
                return Ok(EnclosureStreamSetup {
                    resp,
                    resume_offset: 0,
                    etag: resp_etag,
                    last_modified: resp_lm,
                    total_bytes,
                    expected_response_bytes,
                });
            }

            return Err(MonarrError::Network(format!(
                "rss enclosure returned HTTP {status}"
            )));
        }

        Err(MonarrError::Network(
            "rss enclosure failed after range reset".into(),
        ))
    }

    async fn load_enclosure_history(&self, item_id: &str) -> Vec<EnclosureHistoryEntry> {
        let key = format!("rss.enclosure.history.v1.{item_id}");
        self.db
            .get_kv(&key)
            .await
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_value::<Vec<EnclosureHistoryEntry>>(v).ok())
            .unwrap_or_default()
    }

    async fn record_enclosure_history(
        &self,
        item_id: &str,
        mut entry: EnclosureHistoryEntry,
    ) -> Result<()> {
        entry.media_url = monarr_core::redact_url_secrets(&entry.media_url);
        let key = format!("rss.enclosure.history.v1.{item_id}");
        let mut history = self.load_enclosure_history(item_id).await;
        if let Some(existing) = history.iter_mut().find(|h| h.media_url == entry.media_url) {
            *existing = entry;
        } else {
            history.push(entry);
            if history.len() > MAX_ENCLOSURE_HISTORY_ENTRIES {
                let overflow = history.len() - MAX_ENCLOSURE_HISTORY_ENTRIES;
                history.drain(0..overflow);
            }
        }
        self.db.set_kv(&key, &json!(history)).await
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
                let existing_kind: Option<String> = self
                    .db
                    .with_conn({
                        let id = existing_id.clone();
                        move |conn| {
                            conn.query_row(
                                "SELECT kind FROM catalog_items WHERE id = ?1",
                                params![id],
                                |r| r.get(0),
                            )
                            .optional()
                            .map_err(|e| MonarrError::Database(e.to_string()))
                        }
                    })
                    .await?;
                match existing_kind.as_deref().and_then(MediaKind::parse) {
                    Some(MediaKind::ChannelFeed) => return Ok(existing_id.clone()),
                    Some(other) => {
                        return Err(MonarrError::Policy(format!(
                            "rss feed '{}' cannot promote enclosure into non-feed catalog kind '{}'",
                            feed_id,
                            other.as_str()
                        )));
                    }
                    None if existing_kind.is_some() => {
                        return Err(MonarrError::Policy(format!(
                            "rss feed '{feed_id}' references unknown catalog kind",
                        )));
                    }
                    None => {}
                }
            }
        }
        let cid = format!("rss-feed-{feed_id}");
        let safe_title = if feed_title.trim_start().starts_with("http://")
            || feed_title.trim_start().starts_with("https://")
        {
            url_fallback_title(feed_title)
        } else {
            feed_title.to_string()
        };
        let now = Utc::now();
        self.db
            .upsert_catalog_item(&CatalogItem {
                id: cid.clone(),
                kind: MediaKind::ChannelFeed,
                title: safe_title.clone(),
                year: None,
                external_id: Some(feed_id.to_string()),
                monitored: feed.is_some_and(|f| f.enabled),
                quality_profile: "feeds-audio".to_string(),
                root_path: root.join(sanitize_path_segment(&safe_title)),
                status: "continuing".to_string(),
                metadata_json: json!({
                    "source": "rss",
                    "feed_id": feed_id,
                    "feed_url": feed.map(|f| monarr_core::redact_url_secrets(&f.feed_url)),
                }),
                created_at: now,
                updated_at: now,
            })
            .await?;
        self.db.set_rss_feed_catalog_item(feed_id, &cid).await?;
        Ok(cid)
    }

    /// Read-only retention pass over every feed, enabled or not. Returns
    /// ordered (feed ID, item ID) candidates and touches no files or rows.
    pub async fn preview_retention(&self) -> Result<Vec<(String, String)>> {
        let default_days = self.cfg.read().await.retention_days;
        let now = Utc::now();
        let mut after = String::new();
        let mut through: Option<String> = None;
        let mut candidates = Vec::new();
        loop {
            let (bound, ids) = self
                .db
                .retention_ids(
                    PollInventory::Rss,
                    &after,
                    through.as_deref(),
                    RETENTION_PAGE,
                )
                .await?;
            for id in &ids {
                let Some(feed) = self.db.get_rss_feed(id).await? else {
                    continue;
                };
                let Some(policy) = RetentionPolicy::for_feed(&feed, default_days, now) else {
                    continue;
                };
                let items = self.db.list_downloaded_rss_items_for_feed(&feed.id).await?;
                candidates.extend(
                    items
                        .iter()
                        .enumerate()
                        .filter(|(idx, it)| policy.prunes(*idx, it))
                        .map(|(_, it)| (feed.id.clone(), it.id.clone())),
                );
            }
            let Some(last) = ids.last() else {
                break;
            };
            if ids.len() < RETENTION_PAGE || *last == bound {
                break;
            }
            after.clone_from(last);
            through = Some(bound);
        }
        Ok(candidates)
    }

    /// Explicit retention over exactly the candidates the stable-paged
    /// preview reports. Counts an item only after its file was actually
    /// unlinked and its row update committed. A missing mount, missing file
    /// or protected file keeps the row untouched. A failed row update stops
    /// the pass so no further files are unlinked against a failing database.
    /// Inspect-ready RSS retention pruning returning per-item recycle provenance summaries.
    pub async fn apply_retention_detailed(&self) -> Result<Vec<Value>> {
        let cfg = self.cfg.read().await.clone();
        let candidates = self.preview_retention().await?;
        let mut pruned = Vec::new();
        let mut cached_root: Option<(String, PathBuf)> = None;
        for (feed_id, item_id) in candidates {
            // Recheck at execution so a row changed since preview is left alone.
            let Some(it) = self.db.get_rss_feed_item(&item_id).await? else {
                continue;
            };
            if it.status != "downloaded" || it.feed_id != feed_id {
                continue;
            }
            let Some(ref fp) = it.file_path else {
                warn!(item_id = %it.id, "rss retention kept row without a file path");
                continue;
            };
            if !matches!(cached_root, Some((ref id, _)) if *id == feed_id) {
                let feed = self.db.get_rss_feed(&feed_id).await?;
                let root = self.effective_feed_root(&cfg, feed.as_ref()).await;
                cached_root = Some((feed_id.clone(), root));
            }
            let Some((_, ref root)) = cached_root else {
                continue;
            };
            match recycle_and_commit_feed_output(
                &self.db,
                root,
                FeedSource::Rss,
                &it.id,
                fp,
                it.media_file_id.as_deref(),
                "retention_pruned",
            )
            .await
            {
                Ok(summary) => {
                    pruned.push(
                        serde_json::to_value(summary)
                            .map_err(|e| MonarrError::Internal(e.to_string()))?,
                    );
                }
                Err(FeedRemovalError::Skipped(e)) => {
                    warn!(item_id = %it.id, error = %e, "rss retention skipped protected file");
                    continue;
                }
                Err(FeedRemovalError::CommitFailed(e)) => {
                    warn!(
                        item_id = %it.id,
                        committed = pruned.len(),
                        error = %e,
                        "rss retention stopped, row update failed after staging"
                    );
                    return Err(e);
                }
            }
        }
        Ok(pruned)
    }

    pub async fn apply_retention(&self) -> Result<usize> {
        Ok(self.apply_retention_detailed().await?.len())
    }
}

/// Per-feed retention eligibility shared by preview and apply.
#[derive(Clone, Copy)]
struct RetentionPolicy {
    max_keep: Option<u32>,
    cutoff: Option<DateTime<Utc>>,
}

impl RetentionPolicy {
    fn for_feed(feed: &RssFeedRow, default_days: u32, now: DateTime<Utc>) -> Option<Self> {
        let days = feed.retention_days.unwrap_or(default_days);
        if days == 0 && feed.max_items_keep.is_none() {
            return None;
        }
        Some(Self {
            max_keep: feed.max_items_keep,
            cutoff: (days > 0).then(|| monarr_core::utc_days_ago(now, u64::from(days))),
        })
    }

    /// `idx` is the item position among downloaded items, newest first.
    fn prunes(&self, idx: usize, item: &RssFeedItemRow) -> bool {
        let over_count = self.max_keep.is_some_and(|m| idx >= m as usize);
        let over_age = self.cutoff.is_some_and(|c| {
            item.published_at
                .or(item.downloaded_at)
                .is_some_and(|dt| dt < c)
        });
        over_count || over_age
    }
}

enum RssFetchOutcome {
    NotModified {
        etag: Option<String>,
        last_modified: Option<String>,
    },
    Fetched {
        body: String,
        etag: Option<String>,
        last_modified: Option<String>,
    },
}

fn parse_content_range(header: &str) -> Option<(u64, u64, Option<u64>)> {
    let rest = header.trim().strip_prefix("bytes ")?;
    let (range_part, total_part) = rest.split_once('/')?;
    let (start_s, end_s) = range_part.split_once('-')?;
    let start: u64 = start_s.trim().parse().ok()?;
    let end: u64 = end_s.trim().parse().ok()?;
    if end < start {
        return None;
    }
    let total = if total_part.trim() == "*" {
        None
    } else {
        Some(total_part.trim().parse::<u64>().ok()?)
    };
    Some((start, end, total))
}

fn map_opml_feed_kind_for_import(preview_kind: &str) -> String {
    match preview_kind.trim().to_ascii_lowercase().as_str() {
        "podcast" => "podcast".to_string(),
        "video_rss" => "video_rss".to_string(),
        "generic" | "atom" => "generic".to_string(),
        _ => "generic".to_string(),
    }
}

fn infer_enclosure_ext(url: &str, mime: Option<&str>) -> String {
    if let Ok(parsed) = Url::parse(url) {
        if let Some(seg) = parsed.path_segments().and_then(|mut s| s.next_back()) {
            if let Some((_, ext)) = seg.rsplit_once('.') {
                let clean = ext.trim().to_ascii_lowercase();
                if matches!(
                    clean.as_str(),
                    "mp3"
                        | "m4a"
                        | "mp4"
                        | "mkv"
                        | "webm"
                        | "opus"
                        | "ogg"
                        | "flac"
                        | "aac"
                        | "wav"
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
        Some("audio/wav" | "audio/x-wav" | "audio/wave") => "wav".into(),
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

enum PublishTarget {
    New(PathBuf),
    AlreadyPublished(PathBuf),
}

enum CandidateDiskState {
    Free,
    SamePayload,
    Occupied,
}

async fn blocking_storage<T: Send + 'static>(
    f: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| MonarrError::Storage(e.to_string()))?
}

fn sha256_file(path: &Path) -> Result<Vec<u8>> {
    let mut f = std::fs::File::open(path).map_err(|e| MonarrError::Storage(e.to_string()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = std::io::Read::read(&mut f, &mut buf)
            .map_err(|e| MonarrError::Storage(e.to_string()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().to_vec())
}

fn check_no_symlink_under_root(root: &Path, path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(root) {
        Ok(m) if m.file_type().is_symlink() => {
            return Err(MonarrError::Storage(format!(
                "refusing symlink rss output root '{}'",
                root.display()
            )));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(MonarrError::Storage(e.to_string())),
    }
    let rel = path.strip_prefix(root).map_err(|_| {
        MonarrError::Storage(format!(
            "rss path '{}' is outside root '{}'",
            path.display(),
            root.display()
        ))
    })?;
    let mut cur = root.to_path_buf();
    for comp in rel.components() {
        let std::path::Component::Normal(seg) = comp else {
            return Err(MonarrError::Storage(format!(
                "unsafe path component in rss path '{}'",
                path.display()
            )));
        };
        cur.push(seg);
        match std::fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(MonarrError::Storage(format!(
                    "refusing symlink in rss directory ancestry '{}'",
                    cur.display()
                )));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(MonarrError::Storage(e.to_string())),
        }
    }
    Ok(())
}

fn inspect_candidate_on_disk(cand: &Path, expected_sha256: &[u8]) -> Result<CandidateDiskState> {
    match std::fs::symlink_metadata(cand) {
        Ok(m) => {
            if m.is_file() && m.len() > 0 && sha256_file(cand).is_ok_and(|d| d == expected_sha256) {
                Ok(CandidateDiskState::SamePayload)
            } else {
                Ok(CandidateDiskState::Occupied)
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let (Some(parent), Some(name)) =
                (cand.parent(), cand.file_name().and_then(|n| n.to_str()))
            {
                let folded = name.to_lowercase();
                match std::fs::read_dir(parent) {
                    Ok(entries) => {
                        for entry in entries {
                            let entry = entry.map_err(|e| MonarrError::Storage(e.to_string()))?;
                            if entry.file_name().to_string_lossy().to_lowercase() == folded {
                                return Ok(CandidateDiskState::Occupied);
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(MonarrError::Storage(e.to_string())),
                }
            }
            Ok(CandidateDiskState::Free)
        }
        Err(e) => Err(MonarrError::Storage(e.to_string())),
    }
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

#[cfg(test)]
mod playback_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration as ChronoDuration;

    #[tokio::test]
    async fn wake_download_queue_notifies_waiter() {
        let db = Database::open_in_memory().unwrap();
        let engine = RssFeedEngine::new(FeedsDomainConfig::default(), db, EventBus::default());
        let waiter = engine.queue_notify.notified();
        engine.wake_download_queue();
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("wake_download_queue should notify queue_notify");
    }

    #[tokio::test]
    async fn poll_inventory_visits_all_enabled_sources_once_and_resumes_at_a_page_boundary() {
        let db = Database::open_in_memory().unwrap();
        db.with_conn(|conn| {
            conn.execute_batch(
                "WITH RECURSIVE ids(n) AS (VALUES(0) UNION ALL SELECT n+1 FROM ids WHERE n<501)
                 INSERT INTO rss_feeds(id,title,feed_url,enabled,created_at,updated_at)
                 SELECT printf('%04d',n),'same','https://example.org/'||n,n>0,'','' FROM ids;
                 WITH RECURSIVE ids(n) AS (VALUES(0) UNION ALL SELECT n+1 FROM ids WHERE n<1001)
                 INSERT INTO youtube_channels(channel_id,title,channel_url,download_enabled,created_at,updated_at)
                 SELECT printf('%04d',n),'same','https://example.org/'||n,n>0,'','' FROM ids;",
            ).map_err(|e| MonarrError::Database(e.to_string()))
        }).await.unwrap();
        let notify = Notify::new();
        for (source, size, key, result_key) in [
            (PollInventory::Rss, 501, "rss.poll.cursor", "feeds_polled"),
            (
                PollInventory::YouTube,
                1001,
                "youtube.poll.cursor",
                "channels_polled",
            ),
        ] {
            let mut visits = Vec::new();
            let report = poll_inventory(&db, source, &notify, |id| {
                visits.push(id.clone());
                let db = db.clone();
                async move {
                    if id == "0001" && matches!(source, PollInventory::Rss) {
                        db.with_conn(|conn| {
                            conn.execute_batch(
                                "DELETE FROM rss_feeds WHERE id='0001';
                                 INSERT INTO rss_feeds(id,title,feed_url,enabled,created_at,updated_at)
                                 VALUES('9999','later','https://example.org/later',1,'','')",
                            ).map_err(|e| MonarrError::Database(e.to_string()))
                        }).await?;
                    }
                    if id == "0064" {
                        return Err(MonarrError::Internal("simulated feed outage".into()));
                    }
                    Ok(json!({"queued": 1}))
                }
            }).await.unwrap();
            let expected = (1..=size).map(|n| format!("{n:04}")).collect::<Vec<_>>();
            assert_eq!(visits, expected);
            assert_eq!(report[result_key], size - 1);
            assert_eq!(report["error_count"], 1);
            db.set_kv(key, &json!({"after": "0064", "through": expected.last()}))
                .await
                .unwrap();
            visits.clear();
            poll_inventory(&db, source, &notify, |id| {
                visits.push(id);
                async { Ok(json!({})) }
            })
            .await
            .unwrap();
            assert_eq!(visits, expected[POLL_BATCH..]);
            assert!(db.get_kv(key).await.unwrap().unwrap()["through"].is_null());
        }
    }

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
        rss_download_removal_trial(false).await;
    }

    #[tokio::test]
    async fn rss_retention_holds_replaced_catalog_file_even_after_original_returns() {
        rss_download_removal_trial(true).await;
    }

    async fn rss_download_removal_trial(replace: bool) {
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
        if replace {
            // A same-length replacement at the old path is not the catalog file.
            let old = fp.with_extension("saved");
            std::fs::rename(&fp, &old).unwrap();
            std::fs::write(&fp, b"new!-mp3-audio").unwrap();
            assert_eq!(engine.apply_retention().await.unwrap(), 0);
            assert!(engine
                .item_action(&items[0].id, "delete_file")
                .await
                .is_err());
            assert_eq!(std::fs::read(&fp).unwrap(), b"new!-mp3-audio");
            std::fs::remove_file(&fp).unwrap();
            std::fs::rename(&old, &fp).unwrap();
            // Discovery of a replacement creates a durable identity hold.
            // Returning the original does not amount to manual reconciliation.
            assert_eq!(engine.apply_retention().await.unwrap(), 0);
            assert_eq!(std::fs::read(&fp).unwrap(), b"mock-mp3-audio");
            let item = db.get_rss_feed_item(&items[0].id).await.unwrap().unwrap();
            assert_eq!(item.status, "downloaded");
            assert_eq!(item.media_file_id, items[0].media_file_id);
            server_task.abort();
            return;
        }
        let pruned = engine.apply_retention().await.unwrap();
        assert_eq!(pruned, 1);
        assert!(!fp.exists());

        server_task.abort();
    }

    #[tokio::test]
    async fn rss_retention_preview_reaches_disabled_feed_501_without_side_effects() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let expired_file = tmp.path().join("expired.mp3");
        std::fs::write(&expired_file, b"expired-audio").unwrap();
        let old = (Utc::now() - ChronoDuration::days(40)).to_rfc3339();
        let recent = (Utc::now() - ChronoDuration::days(2)).to_rfc3339();
        let path = expired_file.to_string_lossy().replace('\'', "''");
        // Feed 0501 is disabled, so it sorts after the first 500 listed feeds.
        // Feed 0001 holds an old item but has no retention policy.
        let seed = format!(
            "WITH RECURSIVE ids(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM ids WHERE n<501)
             INSERT INTO rss_feeds(id,title,feed_url,enabled,created_at,updated_at)
             SELECT printf('%04d',n),'same','https://example.org/'||n,n<501,'','' FROM ids;
             UPDATE rss_feeds SET retention_days=30 WHERE id='0501';
             INSERT INTO rss_feed_items(id,feed_id,item_guid,title,media_url,published_at,status,file_path,created_at,updated_at)
             VALUES ('no-policy','0001','a','old','https://example.org/a','{old}','downloaded',NULL,'',''),
                    ('recent','0501','b','new','https://example.org/b','{recent}','downloaded',NULL,'',''),
                    ('expired','0501','c','old','https://example.org/c','{old}','downloaded','{path}','','');"
        );
        db.with_conn(move |conn| {
            conn.execute_batch(&seed)
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        let cfg = FeedsDomainConfig {
            root_path: tmp.path().to_path_buf(),
            retention_days: 0,
            ..Default::default()
        };
        let engine = RssFeedEngine::new(cfg, db.clone(), EventBus::default());

        let candidates = engine.preview_retention().await.unwrap();
        assert_eq!(
            candidates,
            vec![("0501".to_string(), "expired".to_string())]
        );
        assert_eq!(std::fs::read(&expired_file).unwrap(), b"expired-audio");
        let (items, _) = db.list_rss_feed_items(None, None, 10, 0).await.unwrap();
        assert_eq!(items.len(), 3);
        assert!(items
            .iter()
            .all(|it| it.status == "downloaded" && it.skip_reason.is_none()));
    }

    #[tokio::test]
    async fn rss_explicit_retention_and_manual_delete_keep_rows_for_missing_mount_or_file() {
        fn sql(p: &Path) -> String {
            p.to_string_lossy().replace('\'', "''")
        }
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let mounted = tmp.path().join("mounted");
        std::fs::create_dir_all(&mounted).unwrap();
        let present = mounted.join("present.mp3");
        std::fs::write(&present, b"present-audio").unwrap();
        let gone = mounted.join("gone.mp3");
        let absent_root = tmp.path().join("absent-mount");
        let unmounted = absent_root.join("episode.mp3");
        let old = (Utc::now() - ChronoDuration::days(40)).to_rfc3339();
        let seed = format!(
            "INSERT INTO rss_feeds(id,title,feed_url,enabled,output_root,retention_days,created_at,updated_at)
             VALUES ('mounted','m','https://example.org/m',1,'{m}',30,'',''),
                    ('unmounted','u','https://example.org/u',1,'{u}',30,'','');
             INSERT INTO rss_feed_items(id,feed_id,item_guid,title,media_url,published_at,status,file_path,created_at,updated_at)
             VALUES ('present','mounted','a','old','https://example.org/a','{old}','downloaded','{p}','',''),
                    ('missing-file','mounted','b','old','https://example.org/b','{old}','downloaded','{g}','',''),
                    ('missing-mount','unmounted','c','old','https://example.org/c','{old}','downloaded','{x}','','');",
            m = sql(&mounted),
            u = sql(&absent_root),
            p = sql(&present),
            g = sql(&gone),
            x = sql(&unmounted),
        );
        db.with_conn(move |conn| {
            conn.execute_batch(&seed)
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        let cfg = FeedsDomainConfig {
            root_path: tmp.path().to_path_buf(),
            retention_days: 0,
            ..Default::default()
        };
        let engine = RssFeedEngine::new(cfg, db.clone(), EventBus::default());

        // Only the file actually unlinked counts as a prune.
        assert_eq!(engine.apply_retention().await.unwrap(), 1);
        assert!(!present.exists());
        for id in ["missing-file", "missing-mount"] {
            assert!(engine.item_action(id, "delete_file").await.is_err());
        }

        let pruned = db.get_rss_feed_item("present").await.unwrap().unwrap();
        assert_eq!(pruned.status, "deleted");
        assert_eq!(pruned.skip_reason.as_deref(), Some("retention_pruned"));
        for (id, path) in [("missing-file", &gone), ("missing-mount", &unmounted)] {
            let row = db.get_rss_feed_item(id).await.unwrap().unwrap();
            assert_eq!(row.status, "downloaded", "{id} row must survive");
            assert!(row.skip_reason.is_none(), "{id} row must not be marked");
            assert_eq!(row.file_path.as_deref(), path.to_str());
        }
        assert!(!absent_root.exists());
    }

    #[tokio::test]
    async fn rss_retention_aborted_status_update_preserves_row_and_original_bytes_across_reopen() {
        fn sql(p: &Path) -> String {
            p.to_string_lossy().replace('\'', "''")
        }
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("rss-recovery.db");
        let db = Database::open(&db_path).unwrap();
        let mounted = tmp.path().join("mounted");
        std::fs::create_dir_all(&mounted).unwrap();
        let present = mounted.join("present.mp3");
        let manual = mounted.join("manual.mp3");
        std::fs::write(&present, b"present-audio").unwrap();
        std::fs::write(&manual, b"manual-audio").unwrap();
        let old = (Utc::now() - ChronoDuration::days(40)).to_rfc3339();
        let recent = (Utc::now() - ChronoDuration::days(2)).to_rfc3339();
        let seed = format!(
            "INSERT INTO rss_feeds(id,title,feed_url,enabled,output_root,retention_days,created_at,updated_at)
             VALUES ('mounted','m','https://example.org/m',1,'{m}',30,'','');
             INSERT INTO rss_feed_items(id,feed_id,item_guid,title,media_url,published_at,status,file_path,created_at,updated_at)
             VALUES ('present','mounted','a','old','https://example.org/a','{old}','downloaded','{p}','',''),
                    ('manual','mounted','b','new','https://example.org/b','{recent}','downloaded','{man}','','');",
            m = sql(&mounted),
            p = sql(&present),
            man = sql(&manual),
        );
        db.with_conn(move |conn| {
            conn.execute_batch(&format!(
                "{seed}
                     CREATE TRIGGER inject_rss_fail BEFORE UPDATE ON rss_feed_items
                     BEGIN SELECT RAISE(ABORT, 'injected'); END;"
            ))
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        let cfg = FeedsDomainConfig {
            root_path: tmp.path().to_path_buf(),
            retention_days: 0,
            ..Default::default()
        };
        let engine = RssFeedEngine::new(cfg.clone(), db.clone(), EventBus::default());

        assert!(engine.apply_retention().await.is_err());
        assert!(engine.item_action("manual", "delete_file").await.is_err());

        drop(engine);
        drop(db);
        let db = Database::open(&db_path).unwrap();
        for (id, path, bytes) in [
            ("present", &present, b"present-audio".as_slice()),
            ("manual", &manual, b"manual-audio".as_slice()),
        ] {
            let row = db.get_rss_feed_item(id).await.unwrap().unwrap();
            assert_eq!(row.status, "downloaded");
            assert!(row.skip_reason.is_none());
            assert_eq!(row.file_path.as_deref(), path.to_str());
            assert_eq!(std::fs::read(path).unwrap(), bytes);
            assert!(db
                .get_kv(&format!("feed.recycle.intent.v1.rss.{id}"))
                .await
                .unwrap()
                .is_none());
        }

        // Clear the injected DB failure and verify restart/retry commits both paths cleanly.
        db.with_conn(|conn| {
            conn.execute_batch("DROP TRIGGER inject_rss_fail;")
                .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await
        .unwrap();
        let engine = RssFeedEngine::new(cfg, db.clone(), EventBus::default());

        assert_eq!(engine.apply_retention().await.unwrap(), 1);
        assert!(!present.exists());
        let pruned = db.get_rss_feed_item("present").await.unwrap().unwrap();
        assert_eq!(pruned.status, "deleted");
        assert_eq!(pruned.skip_reason.as_deref(), Some("retention_pruned"));
        assert!(pruned.file_path.is_none());

        assert_eq!(std::fs::read(&manual).unwrap(), b"manual-audio");
        engine.item_action("manual", "delete_file").await.unwrap();
        assert!(!manual.exists());
        let deleted = db.get_rss_feed_item("manual").await.unwrap().unwrap();
        assert_eq!(deleted.status, "deleted");
        assert_eq!(deleted.skip_reason.as_deref(), Some("manual_delete"));
        assert!(deleted.file_path.is_none());
    }

    #[tokio::test]
    async fn rss_shared_enclosure_same_path_across_feeds_never_stages_or_unlinks_across_reopen() {
        fn sql(p: &Path) -> String {
            p.to_string_lossy().replace('\'', "''")
        }
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("shared-enclosure.db");
        let mounted = tmp.path().join("mounted");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&mounted).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let shared = mounted.join("shared.mp3");
        let unshared = mounted.join("unshared.mp3");
        let manual = mounted.join("manual.mp3");
        let alias_src = mounted.join("alias-src.mp3");
        #[cfg(unix)]
        let alias_link = mounted.join("alias-link.mp3");
        let outside_target = outside.join("target.mp3");
        let sym_file = mounted.join("sym.mp3");

        std::fs::write(&shared, b"shared-enclosure-bytes").unwrap();
        std::fs::write(&unshared, b"unshared-enclosure-bytes").unwrap();
        std::fs::write(&manual, b"manual-enclosure-bytes").unwrap();
        std::fs::write(&alias_src, b"alias-enclosure-bytes").unwrap();
        std::fs::write(&outside_target, b"outside-target-bytes").unwrap();
        #[cfg(unix)]
        {
            std::fs::hard_link(&alias_src, &alias_link).unwrap();
            std::os::unix::fs::symlink(&outside_target, &sym_file).unwrap();
        }

        let shared_id = StorageEngine::inspect_file(&shared).unwrap();
        let shared_sha = Sha256::digest(b"shared-enclosure-bytes").to_vec();
        let unshared_id = StorageEngine::inspect_file(&unshared).unwrap();
        let unshared_sha = Sha256::digest(b"unshared-enclosure-bytes").to_vec();
        let manual_id = StorageEngine::inspect_file(&manual).unwrap();
        let manual_sha = Sha256::digest(b"manual-enclosure-bytes").to_vec();

        let old = (Utc::now() - ChronoDuration::days(40)).to_rfc3339();
        let recent = (Utc::now() - ChronoDuration::days(2)).to_rfc3339();
        let m_sql = sql(&mounted);
        let shared_sql = sql(&shared);
        let unshared_sql = sql(&unshared);
        let manual_sql = sql(&manual);
        let alias_sql = sql(&alias_src);
        let sym_sql = sql(&sym_file);
        let unshared_id_sql = unshared_id.clone();
        let unshared_sha_sql = unshared_sha.clone();

        let db = Database::open(&db_path).unwrap();
        db.with_conn(move |conn| {
            conn.execute_batch(&format!(
                "INSERT INTO catalog_items(id,kind,title,monitored,quality_profile,root_path,status,metadata_json,created_at,updated_at)
                 VALUES ('cat-1','channel_feed','Feed 1',1,'default','{m_sql}','continuing','{{}}','',''),
                        ('cat-2','channel_feed','Feed 2',1,'default','{m_sql}','continuing','{{}}','','');
                 INSERT INTO rss_feeds(id,title,feed_url,enabled,output_root,retention_days,catalog_item_id,created_at,updated_at)
                 VALUES ('f1','Feed 1','https://example.org/f1.xml',1,'{m_sql}',30,'cat-1','',''),
                        ('f2','Feed 2','https://example.org/f2.xml',1,'{m_sql}',30,'cat-2','','');"
            ))
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            for (mid, cid, path_sql, ident, sha) in [
                ("mf-shared", "cat-2", &shared_sql, &shared_id, &shared_sha),
                ("mf-unshared", "cat-1", &unshared_sql, &unshared_id_sql, &unshared_sha_sql),
            ] {
                conn.execute(
                    "INSERT INTO media_files(id,catalog_item_id,path,size_bytes,dev,ino,quality_label,score,imported_at,superseded)
                     VALUES (?1,?2,?3,?4,?5,?6,'',0,'',0)",
                    params![
                        mid,
                        cid,
                        path_sql,
                        ident.size_bytes as i64,
                        ident.dev as i64,
                        ident.ino as i64
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.execute(
                    "INSERT INTO media_file_revisions(media_file_id,sha256,stat_token) VALUES (?1,?2,'')",
                    params![mid, sha],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                conn.execute(
                    "INSERT INTO inode_index(path,dev,ino,nlink,size_bytes,modified_at) VALUES (?1,?2,?3,1,?4,'')",
                    params![
                        path_sql,
                        ident.dev as i64,
                        ident.ino as i64,
                        ident.size_bytes as i64
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            conn.execute_batch(&format!(
                "INSERT INTO rss_feed_items(id,feed_id,item_guid,title,media_url,published_at,status,file_path,media_file_id,created_at,updated_at)
                 VALUES ('i1-expired','f1','guid-f1','Shared Ep','https://example.org/shared.mp3','{old}','downloaded','{shared_sql}','mf-shared','',''),
                        ('i2-needed','f2','guid-f2','Shared Ep','https://example.org/shared.mp3','{recent}','downloaded','{shared_sql}','mf-shared','',''),
                        ('i2-queued','f2','guid-f2-q','Queued Ep','https://example.org/queued.mp3','{recent}','queued',NULL,NULL,'',''),
                        ('i1-unshared','f1','guid-f1-u','Unshared Ep','https://example.org/unshared.mp3','{old}','downloaded','{unshared_sql}','mf-unshared','',''),
                        ('i2-manual','f2','guid-f2-m','Manual Ep','https://example.org/manual.mp3','{recent}','downloaded','{manual_sql}',NULL,'',''),
                        ('i1-alias','f1','guid-f1-a','Alias Ep','https://example.org/alias.mp3','{old}','downloaded','{alias_sql}',NULL,'',''),
                        ('i1-sym','f1','guid-f1-s','Sym Ep','https://example.org/sym.mp3','{old}','downloaded','{sym_sql}',NULL,'','');"
            ))
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let cfg = FeedsDomainConfig {
            root_path: tmp.path().to_path_buf(),
            retention_days: 0,
            ..Default::default()
        };
        let engine = RssFeedEngine::new(cfg.clone(), db.clone(), EventBus::default());

        // Expiry prunes only the unshared expired item; shared, hardlinked, and symlinked items stay untouched.
        assert_eq!(engine.apply_retention().await.unwrap(), 1);
        assert!(!unshared.exists());
        let unshared_row = db.get_rss_feed_item("i1-unshared").await.unwrap().unwrap();
        assert_eq!(unshared_row.status, "deleted");
        assert_eq!(
            unshared_row.skip_reason.as_deref(),
            Some("retention_pruned")
        );

        assert!(engine
            .item_action("i1-expired", "delete_file")
            .await
            .is_err());
        #[cfg(unix)]
        {
            assert!(engine.item_action("i1-alias", "delete_file").await.is_err());
            assert!(engine.item_action("i1-sym", "delete_file").await.is_err());
        }

        let recycle_dir = mounted.join(".monarr-recycle");
        let staged_entries: Vec<PathBuf> = std::fs::read_dir(&recycle_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(staged_entries.len(), 1);
        let staged_unshared = staged_entries[0].clone();
        let staged_unshared_bytes = std::fs::read(&staged_unshared).unwrap();
        assert_eq!(staged_unshared_bytes, b"unshared-enclosure-bytes");
        assert_eq!(
            Sha256::digest(&staged_unshared_bytes).to_vec(),
            unshared_sha
        );
        let staged_unshared_id = StorageEngine::inspect_file(&staged_unshared).unwrap();
        assert_eq!(
            (
                staged_unshared_id.dev,
                staged_unshared_id.ino,
                staged_unshared_id.size_bytes,
                staged_unshared_id.nlink,
            ),
            (unshared_id.dev, unshared_id.ino, unshared_id.size_bytes, 1)
        );
        let unshared_op = staged_unshared
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .strip_suffix("-0")
            .unwrap()
            .to_owned();
        let unshared_receipt = db
            .get_kv(&format!("feed.recycle.committed.v1.{unshared_op}"))
            .await
            .unwrap()
            .expect("committed receipt for unshared item");
        assert_eq!(unshared_receipt["item"], "i1-unshared");
        assert_eq!(unshared_receipt["reason"], "retention_pruned");
        assert_eq!(unshared_receipt["path"], unshared.to_str().unwrap());
        assert_eq!(unshared_receipt["media"], "mf-unshared");
        for id in ["i1-expired", "i1-unshared", "i1-alias", "i1-sym"] {
            assert!(db
                .get_kv(&format!("feed.recycle.intent.v1.rss.{id}"))
                .await
                .unwrap()
                .is_none());
        }

        drop(engine);
        drop(db);

        // Reopen DB and engine: shared enclosure, catalog refs, aliases, symlinks, and queued progress remain intact.
        let db = Database::open(&db_path).unwrap();
        let engine = RssFeedEngine::new(cfg, db.clone(), EventBus::default());

        assert_eq!(engine.apply_retention().await.unwrap(), 0);
        assert!(engine
            .item_action("i1-expired", "delete_file")
            .await
            .is_err());
        #[cfg(unix)]
        {
            assert!(engine.item_action("i1-alias", "delete_file").await.is_err());
            assert!(engine.item_action("i1-sym", "delete_file").await.is_err());
        }
        let staged_after_reopen: Vec<PathBuf> = std::fs::read_dir(&recycle_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(staged_after_reopen, vec![staged_unshared.clone()]);
        assert_eq!(
            std::fs::read(&staged_unshared).unwrap(),
            b"unshared-enclosure-bytes"
        );
        assert!(db
            .get_kv(&format!("feed.recycle.committed.v1.{unshared_op}"))
            .await
            .unwrap()
            .is_some());
        for id in ["i1-expired", "i1-unshared", "i1-alias", "i1-sym"] {
            assert!(db
                .get_kv(&format!("feed.recycle.intent.v1.rss.{id}"))
                .await
                .unwrap()
                .is_none());
        }
        assert_eq!(std::fs::read(&shared).unwrap(), b"shared-enclosure-bytes");
        assert_eq!(std::fs::read(&alias_src).unwrap(), b"alias-enclosure-bytes");
        assert_eq!(
            std::fs::read(&outside_target).unwrap(),
            b"outside-target-bytes"
        );
        #[cfg(unix)]
        {
            assert_eq!(
                std::fs::read(&alias_link).unwrap(),
                b"alias-enclosure-bytes"
            );
            assert!(std::fs::symlink_metadata(&sym_file)
                .unwrap()
                .file_type()
                .is_symlink());
        }

        for id in ["i1-expired", "i2-needed"] {
            let row = db.get_rss_feed_item(id).await.unwrap().unwrap();
            assert_eq!(row.status, "downloaded");
            assert!(row.skip_reason.is_none());
            assert_eq!(row.file_path.as_deref(), shared.to_str());
            assert_eq!(row.media_file_id.as_deref(), Some("mf-shared"));
        }
        let queued_row = db.get_rss_feed_item("i2-queued").await.unwrap().unwrap();
        assert_eq!(queued_row.status, "queued");
        assert!(db
            .list_media_files(Some("cat-2".to_owned()))
            .await
            .unwrap()
            .iter()
            .any(|m| m.id == "mf-shared" && m.path == shared));

        // Manual deletion on an unshared item still commits normally.
        engine
            .item_action("i2-manual", "delete_file")
            .await
            .unwrap();
        assert!(!manual.exists());
        let manual_row = db.get_rss_feed_item("i2-manual").await.unwrap().unwrap();
        assert_eq!(manual_row.status, "deleted");
        assert_eq!(manual_row.skip_reason.as_deref(), Some("manual_delete"));

        let staged_after_manual: Vec<PathBuf> = std::fs::read_dir(&recycle_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(staged_after_manual.len(), 2);
        let staged_manual = staged_after_manual
            .into_iter()
            .find(|p| p != &staged_unshared)
            .expect("staged manual enclosure");
        let staged_manual_bytes = std::fs::read(&staged_manual).unwrap();
        assert_eq!(staged_manual_bytes, b"manual-enclosure-bytes");
        assert_eq!(Sha256::digest(&staged_manual_bytes).to_vec(), manual_sha);
        let staged_manual_id = StorageEngine::inspect_file(&staged_manual).unwrap();
        assert_eq!(
            (
                staged_manual_id.dev,
                staged_manual_id.ino,
                staged_manual_id.size_bytes,
                staged_manual_id.nlink,
            ),
            (manual_id.dev, manual_id.ino, manual_id.size_bytes, 1)
        );
        let manual_op = staged_manual
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .strip_suffix("-0")
            .unwrap()
            .to_owned();
        let manual_receipt = db
            .get_kv(&format!("feed.recycle.committed.v1.{manual_op}"))
            .await
            .unwrap()
            .expect("committed receipt for manual item");
        assert_eq!(manual_receipt["item"], "i2-manual");
        assert_eq!(manual_receipt["reason"], "manual_delete");
        assert_eq!(manual_receipt["path"], manual.to_str().unwrap());
        assert!(manual_receipt["media"].is_null());
        assert!(db
            .get_kv("feed.recycle.intent.v1.rss.i2-manual")
            .await
            .unwrap()
            .is_none());
        assert_eq!(std::fs::read(&shared).unwrap(), b"shared-enclosure-bytes");
        assert_eq!(std::fs::read(&alias_src).unwrap(), b"alias-enclosure-bytes");
        #[cfg(unix)]
        assert_eq!(
            std::fs::read(&alias_link).unwrap(),
            b"alias-enclosure-bytes"
        );
    }

    #[test]
    fn add_rss_feed_req_accepts_url_alias() {
        let req: AddRssFeedReq =
            serde_json::from_value(serde_json::json!({"url": "https://example.com/feed.xml"}))
                .expect("deserialize AddRssFeedReq with url alias");
        assert_eq!(req.feed_url, "https://example.com/feed.xml");
    }

    #[test]
    fn ssrf_matrix_blocks_non_public_ipv4_ipv6_metadata_and_port_zero() {
        for blocked in [
            "http://0.0.0.0/feed.xml",
            "http://0.1.2.3/feed.xml",
            "http://100.64.0.1/feed.xml",
            "http://100.100.100.200/latest/meta-data/",
            "http://169.254.169.254/latest/meta-data/",
            "http://192.0.0.1/feed.xml",
            "http://192.0.2.1/feed.xml",
            "http://198.18.0.1/feed.xml",
            "http://240.0.0.1/feed.xml",
            "http://255.255.255.255/feed.xml",
            "http://[::]/feed.xml",
            "http://[::1]/feed.xml",
            "http://[::ffff:169.254.169.254]/latest/meta-data/",
            "http://[::ffff:0:169.254.169.254]/latest/meta-data/",
            "http://[::169.254.169.254]/latest/meta-data/",
            "http://[64:ff9b::169.254.169.254]/latest/meta-data/",
            "http://[64:ff9b:1::1]/feed.xml",
            "http://[2002:a9fe:a9fe::1]/latest/meta-data/",
            "http://[2001::1]/feed.xml",
            "http://[100::1]/feed.xml",
            "http://[fe80::1]/feed.xml",
            "http://[fd00:ec2::254]/latest/meta-data/",
            "http://metadata/feed.xml",
            "http://metadata.goog/feed.xml",
            "http://metadata.google.internal/computeMetadata/v1/",
            "http://ip6-localhost/feed.xml",
            "http://1.0.0.127.in-addr.arpa/feed.xml",
            "https://1.1.1.1:0/feed.xml",
            "https://user:pass@cdn.example.org/feed.xml",
        ] {
            assert!(
                FeedsDomain::validate_safe_feed_url(blocked).is_err(),
                "expected feed SSRF matrix to reject {blocked}"
            );
        }

        for allowed in [
            "https://1.1.1.1/feed.xml",
            "https://[2606:4700:4700::1111]/feed.xml",
            "https://cdn.example.org/podcast.xml",
        ] {
            assert!(
                FeedsDomain::validate_safe_feed_url(allowed).is_ok(),
                "expected feed SSRF matrix to allow {allowed}"
            );
        }
    }

    #[tokio::test]
    async fn rss_loopback_guid_collision_across_feeds_stays_isolated() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://127.0.0.1:{}", addr.port());
        let a_hits = Arc::new(AtomicUsize::new(0));
        let b_hits = Arc::new(AtomicUsize::new(0));
        let a_hits_srv = Arc::clone(&a_hits);
        let b_hits_srv = Arc::clone(&b_hits);

        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let base = base_url.clone();
                let a_hits = Arc::clone(&a_hits_srv);
                let b_hits = Arc::clone(&b_hits_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    if first_line.starts_with("GET /feed-a.xml") {
                        let body = format!(
                            r#"<?xml version="1.0" encoding="utf-8"?>
<rss version="2.0"><channel><title>Podcast A</title>
  <item>
    <title>Shared Episode</title>
    <guid>shared-ep-1</guid>
    <pubDate>Wed, 15 Apr 2026 12:00:00 +0000</pubDate>
    <enclosure url="{base}/a/ep1.mp3" length="12" type="audio/mpeg" />
  </item>
</channel></rss>"#
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/rss+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first_line.starts_with("GET /feed-b.xml") {
                        let body = format!(
                            r#"<?xml version="1.0" encoding="utf-8"?>
<rss version="2.0"><channel><title>Podcast B</title>
  <item>
    <title>Shared Episode</title>
    <guid>shared-ep-1</guid>
    <pubDate>Wed, 15 Apr 2026 12:00:00 +0000</pubDate>
    <enclosure url="{base}/b/ep1.mp3" length="12" type="audio/mpeg" />
  </item>
</channel></rss>"#
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/rss+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first_line.starts_with("GET /a/ep1.mp3") {
                        a_hits.fetch_add(1, Ordering::SeqCst);
                        let payload = b"audio-from-a";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(payload).await;
                    } else if first_line.starts_with("GET /b/ep1.mp3") {
                        b_hits.fetch_add(1, Ordering::SeqCst);
                        let payload = b"audio-from-b";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(payload).await;
                    }
                });
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let cfg = FeedsDomainConfig {
            root_path: tmp.path().to_path_buf(),
            retention_days: 0,
            ..Default::default()
        };
        let engine =
            RssFeedEngine::new(cfg, db.clone(), EventBus::default()).with_test_allow_loopback(true);

        let added_a = engine
            .add_feed(AddRssFeedReq {
                feed_url: format!("http://127.0.0.1:{}/feed-a.xml", addr.port()),
                ..Default::default()
            })
            .await
            .unwrap();
        let added_b = engine
            .add_feed(AddRssFeedReq {
                feed_url: format!("http://127.0.0.1:{}/feed-b.xml", addr.port()),
                ..Default::default()
            })
            .await
            .unwrap();
        let feed_a_id = added_a["feed"]["id"].as_str().unwrap().to_string();
        let feed_b_id = added_b["feed"]["id"].as_str().unwrap().to_string();
        assert_ne!(feed_a_id, feed_b_id);
        assert_eq!(added_a["poll"]["queued"], 1);
        assert_eq!(added_b["poll"]["queued"], 1);

        let batch = engine.process_queue_batch(4).await.unwrap();
        assert_eq!(batch["succeeded"], 2);
        assert_eq!(a_hits.load(Ordering::SeqCst), 1);
        assert_eq!(b_hits.load(Ordering::SeqCst), 1);

        let (items_a, _) = db
            .list_rss_feed_items(Some(&feed_a_id), None, 10, 0)
            .await
            .unwrap();
        let (items_b, _) = db
            .list_rss_feed_items(Some(&feed_b_id), None, 10, 0)
            .await
            .unwrap();
        assert_eq!(items_a.len(), 1);
        assert_eq!(items_b.len(), 1);
        assert_eq!(items_a[0].item_guid, "shared-ep-1");
        assert_eq!(items_b[0].item_guid, "shared-ep-1");
        assert_ne!(items_a[0].id, items_b[0].id);
        assert_eq!(
            std::fs::read(items_a[0].file_path.as_ref().unwrap()).unwrap(),
            b"audio-from-a"
        );
        assert_eq!(
            std::fs::read(items_b[0].file_path.as_ref().unwrap()).unwrap(),
            b"audio-from-b"
        );

        server_task.abort();
    }

    #[tokio::test]
    async fn rss_loopback_changed_url_and_validators_and_304_preserve_known_bytes() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://127.0.0.1:{}", addr.port());
        let phase = Arc::new(AtomicUsize::new(1));
        let v1_dl_hits = Arc::new(AtomicUsize::new(0));
        let v2_dl_hits = Arc::new(AtomicUsize::new(0));
        let phase_srv = Arc::clone(&phase);
        let v1_srv = Arc::clone(&v1_dl_hits);
        let v2_srv = Arc::clone(&v2_dl_hits);

        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let base = base_url.clone();
                let phase = Arc::clone(&phase_srv);
                let v1_dl = Arc::clone(&v1_srv);
                let v2_dl = Arc::clone(&v2_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let lower = req.to_ascii_lowercase();

                    if first_line.starts_with("GET /feed.xml") {
                        let cur_phase = phase.load(Ordering::SeqCst);
                        if cur_phase == 2 && lower.contains("if-none-match: \"v1\"") {
                            let _ = sock
                                .write_all(b"HTTP/1.1 304 Not Modified\r\nETag: \"v1b\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                                .await;
                            return;
                        }
                        let (etag, lm, enc_url, len) = match cur_phase {
                            1 => (
                                "\"v1\"",
                                "Wed, 15 Apr 2026 12:00:00 GMT",
                                format!("{base}/ep1-v1.mp3"),
                                9,
                            ),
                            3 => (
                                "\"v2\"",
                                "Thu, 16 Apr 2026 12:00:00 GMT",
                                format!("{base}/ep1-v1.mp3"),
                                9,
                            ),
                            4 => (
                                "\"v3\"",
                                "Fri, 17 Apr 2026 12:00:00 GMT",
                                format!("{base}/ep1-v2.mp3"),
                                12,
                            ),
                            _ => (
                                "\"v4\"",
                                "Sat, 18 Apr 2026 12:00:00 GMT",
                                format!("{base}/ep1-v1.mp3"),
                                9,
                            ),
                        };
                        let body = format!(
                            r#"<?xml version="1.0" encoding="utf-8"?>
<rss version="2.0"><channel><title>Validator Cast</title>
  <item>
    <title>Episode One</title>
    <guid>ep-1</guid>
    <pubDate>Wed, 15 Apr 2026 12:00:00 +0000</pubDate>
    <enclosure url="{enc_url}" length="{len}" type="audio/mpeg" />
  </item>
</channel></rss>"#
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/rss+xml\r\nETag: {etag}\r\nLast-Modified: {lm}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first_line.starts_with("GET /ep1-v1.mp3") {
                        v1_dl.fetch_add(1, Ordering::SeqCst);
                        let payload = b"v1-audio!";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(payload).await;
                    } else if first_line.starts_with("GET /ep1-v2.mp3") {
                        v2_dl.fetch_add(1, Ordering::SeqCst);
                        let payload = b"v2-new-audio";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(payload).await;
                    }
                });
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let cfg = FeedsDomainConfig {
            root_path: tmp.path().to_path_buf(),
            retention_days: 0,
            ..Default::default()
        };
        let engine =
            RssFeedEngine::new(cfg, db.clone(), EventBus::default()).with_test_allow_loopback(true);

        let added = engine
            .add_feed(AddRssFeedReq {
                feed_url: format!("http://127.0.0.1:{}/feed.xml", addr.port()),
                ..Default::default()
            })
            .await
            .unwrap();
        let feed_id = added["feed"]["id"].as_str().unwrap().to_string();
        assert_eq!(added["poll"]["queued"], 1);
        assert_eq!(engine.process_queue_batch(2).await.unwrap()["succeeded"], 1);
        assert_eq!(v1_dl_hits.load(Ordering::SeqCst), 1);
        let (v1_items, _) = db
            .list_rss_feed_items(Some(&feed_id), None, 10, 0)
            .await
            .unwrap();
        let v1_path = PathBuf::from(v1_items[0].file_path.as_ref().unwrap());
        assert_eq!(std::fs::read(&v1_path).unwrap(), b"v1-audio!");

        // Phase 2: 304 Not Modified must preserve items, update rotated ETag, and never refetch bytes.
        phase.store(2, Ordering::SeqCst);
        let repoll_304 = engine.poll_feed(&feed_id, false).await.unwrap();
        assert_eq!(repoll_304["not_modified"], true);
        assert_eq!(
            db.get_rss_feed(&feed_id)
                .await
                .unwrap()
                .unwrap()
                .etag
                .as_deref(),
            Some("\"v1b\"")
        );
        assert_eq!(engine.process_queue_batch(2).await.unwrap()["processed"], 0);
        assert_eq!(v1_dl_hits.load(Ordering::SeqCst), 1);

        // Phase 3: Changed validator ("v2") with unchanged enclosure URL must NOT refetch known bytes.
        phase.store(3, Ordering::SeqCst);
        let repoll_v2 = engine.poll_feed(&feed_id, false).await.unwrap();
        assert_eq!(repoll_v2["discovered_new"], 0);
        assert_eq!(repoll_v2["queued"], 0);
        assert_eq!(engine.process_queue_batch(2).await.unwrap()["processed"], 0);
        assert_eq!(v1_dl_hits.load(Ordering::SeqCst), 1);

        // Phase 4: Changed enclosure URL under same GUID must re-queue and download the new enclosure.
        phase.store(4, Ordering::SeqCst);
        let repoll_new_url = engine.poll_feed(&feed_id, false).await.unwrap();
        assert_eq!(repoll_new_url["updated_enclosures"], 1);
        assert_eq!(repoll_new_url["queued"], 1);
        assert_eq!(engine.process_queue_batch(2).await.unwrap()["succeeded"], 1);
        assert_eq!(v2_dl_hits.load(Ordering::SeqCst), 1);
        let (items, _) = db
            .list_rss_feed_items(Some(&feed_id), None, 10, 0)
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].status, "downloaded");
        assert_eq!(
            items[0].media_url,
            format!("http://127.0.0.1:{}/ep1-v2.mp3", addr.port())
        );
        let v2_path = PathBuf::from(items[0].file_path.as_ref().unwrap());
        assert_ne!(v2_path, v1_path);
        assert_eq!(std::fs::read(&v1_path).unwrap(), b"v1-audio!");
        assert_eq!(std::fs::read(&v2_path).unwrap(), b"v2-new-audio");
        let media_files = db.list_media_files(None).await.unwrap();
        assert!(media_files
            .iter()
            .any(|m| m.path == v2_path && m.size_bytes == 12));

        // Phase 5: Reverting to previously downloaded enclosure URL in history must NOT refetch.
        phase.store(5, Ordering::SeqCst);
        let repoll_reverted = engine.poll_feed(&feed_id, false).await.unwrap();
        assert_eq!(repoll_reverted["queued"], 0);
        assert_eq!(v1_dl_hits.load(Ordering::SeqCst), 1);

        server_task.abort();
    }

    #[tokio::test]
    async fn rss_loopback_duplicate_polls_and_reopen_preserve_progress() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://127.0.0.1:{}", addr.port());
        let ep1_hits = Arc::new(AtomicUsize::new(0));
        let ep2_hits = Arc::new(AtomicUsize::new(0));
        let ep1_srv = Arc::clone(&ep1_hits);
        let ep2_srv = Arc::clone(&ep2_hits);

        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let base = base_url.clone();
                let ep1_dl = Arc::clone(&ep1_srv);
                let ep2_dl = Arc::clone(&ep2_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    if first_line.starts_with("GET /feed.xml") {
                        let body = format!(
                            r#"<?xml version="1.0" encoding="utf-8"?>
<rss version="2.0"><channel><title>Reopen Cast</title>
  <item>
    <title>Episode 1</title>
    <guid>ep-1</guid>
    <pubDate>Wed, 15 Apr 2026 12:00:00 +0000</pubDate>
    <enclosure url="{base}/ep1.mp3" length="9" type="audio/mpeg" />
  </item>
  <item>
    <title>Episode 2</title>
    <guid>ep-2</guid>
    <pubDate>Thu, 16 Apr 2026 12:00:00 +0000</pubDate>
    <enclosure url="{base}/ep2.mp3" length="9" type="audio/mpeg" />
  </item>
</channel></rss>"#
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/rss+xml\r\nETag: \"v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first_line.starts_with("GET /ep1.mp3") {
                        ep1_dl.fetch_add(1, Ordering::SeqCst);
                        let payload = b"ep1-bytes";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(payload).await;
                    } else if first_line.starts_with("GET /ep2.mp3") {
                        ep2_dl.fetch_add(1, Ordering::SeqCst);
                        let payload = b"ep2-bytes";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(payload).await;
                    }
                });
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("rss-progress.db");
        let cfg = FeedsDomainConfig {
            root_path: tmp.path().to_path_buf(),
            retention_days: 0,
            ..Default::default()
        };

        let feed_id = {
            let db = Database::open(&db_path).unwrap();
            let engine = RssFeedEngine::new(cfg.clone(), db.clone(), EventBus::default())
                .with_test_allow_loopback(true);
            let added = engine
                .add_feed(AddRssFeedReq {
                    feed_url: format!("http://127.0.0.1:{}/feed.xml", addr.port()),
                    ..Default::default()
                })
                .await
                .unwrap();
            let feed_id = added["feed"]["id"].as_str().unwrap().to_string();
            assert_eq!(added["poll"]["queued"], 2);

            // Download only the first item, leaving the second queued.
            assert_eq!(engine.process_queue_batch(1).await.unwrap()["succeeded"], 1);
            assert_eq!(ep1_hits.load(Ordering::SeqCst), 1);
            assert_eq!(ep2_hits.load(Ordering::SeqCst), 0);

            // Duplicate 200 OK poll must not re-queue ep-1 or duplicate ep-2.
            let dup = engine.poll_feed(&feed_id, false).await.unwrap();
            assert_eq!(dup["discovered_new"], 0);
            assert_eq!(dup["queued"], 0);
            feed_id
        };

        // Reopen DB and engine: validator, downloaded item, and queued item must survive.
        let db = Database::open(&db_path).unwrap();
        let engine =
            RssFeedEngine::new(cfg, db.clone(), EventBus::default()).with_test_allow_loopback(true);
        let feed = db.get_rss_feed(&feed_id).await.unwrap().unwrap();
        assert_eq!(feed.etag.as_deref(), Some("\"v1\""));

        let batch = engine.process_queue_batch(4).await.unwrap();
        assert_eq!(batch["processed"], 1);
        assert_eq!(batch["succeeded"], 1);
        assert_eq!(ep1_hits.load(Ordering::SeqCst), 1);
        assert_eq!(ep2_hits.load(Ordering::SeqCst), 1);

        let (items, _) = db
            .list_rss_feed_items(Some(&feed_id), None, 10, 0)
            .await
            .unwrap();
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|it| it.status == "downloaded"));

        server_task.abort();
    }

    #[tokio::test]
    async fn opml_preview_and_import_are_bounded_and_reject_local_and_private_urls() {
        let opml = r#"<?xml version="1.0" encoding="UTF-8"?>
<opml version="2.0">
  <head><title>Podcasts</title></head>
  <body>
    <outline text="Public Tech">
      <outline type="rss" text="Rust Cast" title="Rust Cast" xmlUrl="https://cdn.example.org/rust.xml" description="Systems" />
      <outline type="atom" text="Atom News" xmlUrl="https://feeds.example.org/atom.xml" />
      <outline type="rss" text="Dup Rust" xmlUrl="https://cdn.example.org/rust.xml" />
      <outline type="rss" text="Local File" xmlUrl="file:///etc/passwd" />
      <outline type="rss" text="Loopback" xmlUrl="http://127.0.0.1:8080/secret.xml" />
      <outline type="rss" text="LAN" xmlUrl="http://192.168.1.50/internal.xml" />
      <outline type="rss" text="Metadata" xmlUrl="http://169.254.169.254/latest/meta-data/" />
    </outline>
  </body>
</opml>"#;

        let tmp = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let cfg = FeedsDomainConfig {
            root_path: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let engine = RssFeedEngine::new(cfg, db.clone(), EventBus::default());

        let preview = engine.preview_opml(opml).unwrap();
        assert_eq!(preview.accepted_count, 2);
        assert_eq!(preview.rejected_count, 4);
        assert!(!preview.truncated);
        assert_eq!(
            preview.feeds[0].feed_url,
            "https://cdn.example.org/rust.xml"
        );
        assert_eq!(preview.feeds[1].feed_kind, "atom");

        let serialized = serde_json::to_string(&preview).unwrap();
        for forbidden in ["file://", "127.0.0.1", "192.168.1.50", "169.254.169.254"] {
            assert!(
                !serialized.contains(forbidden),
                "preview must not expose {forbidden}"
            );
        }

        // Dry-run import persists nothing.
        let dry = engine.import_opml(opml, true, false).await.unwrap();
        assert_eq!(dry["dry_run"], true);
        assert_eq!(db.list_rss_feeds(None, 10, 0).await.unwrap().1, 0);

        // Real import persists only safe deduplicated feeds.
        let imported = engine.import_opml(opml, false, false).await.unwrap();
        assert_eq!(imported["imported_count"], 2);
        assert_eq!(imported["rejected_count"], 4);
        let (persisted, total) = db.list_rss_feeds(None, 10, 0).await.unwrap();
        assert_eq!(total, 2);
        let atom_feed = persisted
            .iter()
            .find(|f| f.feed_url == "https://feeds.example.org/atom.xml")
            .expect("atom feed persisted");
        assert_eq!(atom_feed.feed_kind, "generic");
        assert!(!atom_feed.enabled);
        let rss_feed = persisted
            .iter()
            .find(|f| f.feed_url == "https://cdn.example.org/rust.xml")
            .expect("rss feed persisted");
        assert_eq!(rss_feed.feed_kind, "podcast");
        assert!(!rss_feed.enabled);

        // Oversized OPML is rejected before parsing.
        let huge = "a".repeat(MAX_OPML_BODY_BYTES + 1);
        assert!(engine.preview_opml(&huge).is_err());

        // Outline count is bounded at MAX_OPML_OUTLINES.
        let mut many = String::from("<opml version=\"2.0\"><body>");
        for i in 0..=MAX_OPML_OUTLINES {
            many.push_str(&format!(
                "<outline text=\"F{i}\" xmlUrl=\"https://cdn.example.org/feed-{i}.xml\" />"
            ));
        }
        many.push_str("</body></opml>");
        let bounded = engine.preview_opml(&many).unwrap();
        assert!(bounded.truncated);
        assert_eq!(bounded.feeds.len(), MAX_OPML_OUTLINES);
    }

    #[tokio::test]
    async fn rss_loopback_interrupted_download_changed_url_restarts_cleanly_on_replay() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://127.0.0.1:{}", addr.port());
        let phase = Arc::new(AtomicUsize::new(1));
        let v2_saw_range = Arc::new(AtomicBool::new(false));
        let v2_hits = Arc::new(AtomicUsize::new(0));
        let phase_srv = Arc::clone(&phase);
        let v2_range_srv = Arc::clone(&v2_saw_range);
        let v2_hits_srv = Arc::clone(&v2_hits);

        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let base = base_url.clone();
                let phase = Arc::clone(&phase_srv);
                let v2_range = Arc::clone(&v2_range_srv);
                let v2_hits = Arc::clone(&v2_hits_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let lower = req.to_ascii_lowercase();

                    if first_line.starts_with("GET /feed.xml") {
                        let cur_phase = phase.load(Ordering::SeqCst);
                        let (etag, enc_url, len) = match cur_phase {
                            1 => ("\"feed-v1\"", format!("{base}/ep1-v1.mp3"), 15),
                            2 => ("\"feed-v2\"", format!("{base}/ep1-v2.mp3"), 23),
                            _ => ("\"feed-v3\"", format!("{base}/ep1-v3.mp3"), 26),
                        };
                        let sibling_url = format!("{base}/ep-sibling.mp3");
                        let body = format!(
                            r#"<?xml version="1.0" encoding="utf-8"?>
<rss version="2.0"><channel><title>Restart Cast</title>
  <item>
    <title>Episode One</title>
    <guid>ep-1</guid>
    <pubDate>Wed, 15 Apr 2026 12:00:00 +0000</pubDate>
    <enclosure url="{enc_url}" length="{len}" type="audio/mpeg" />
  </item>
  <item>
    <title>Sibling Episode</title>
    <guid>ep-sibling</guid>
    <pubDate>Tue, 14 Apr 2026 12:00:00 +0000</pubDate>
    <enclosure url="{sibling_url}" length="22" type="audio/mpeg" />
  </item>
</channel></rss>"#
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/rss+xml\r\nETag: {etag}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first_line.starts_with("GET /ep1-v1.mp3") {
                        // Advertise 15 bytes with ETag, send only 5 bytes, then drop connection.
                        let resp = "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nETag: \"enc-v1\"\r\nContent-Length: 15\r\nConnection: close\r\n\r\n";
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(b"oldv1").await;
                    } else if first_line.starts_with("GET /ep1-v2.mp3") {
                        if lower.contains("\r\nrange:") {
                            v2_range.store(true, Ordering::SeqCst);
                        }
                        v2_hits.fetch_add(1, Ordering::SeqCst);
                        let payload = b"new-v2-complete-payload";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nETag: \"enc-v2\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(payload).await;
                    } else if first_line.starts_with("GET /ep1-v3.mp3") {
                        let payload = b"new-v3-replacement-payload";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nETag: \"enc-v3\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(payload).await;
                    } else if first_line.starts_with("GET /ep-sibling.mp3") {
                        let payload = b"sibling-intact-payload";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nETag: \"enc-sib\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(payload).await;
                    }
                });
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("rss-interrupted-url.db");
        let cfg = FeedsDomainConfig {
            root_path: tmp.path().to_path_buf(),
            retention_days: 0,
            ..Default::default()
        };

        let show_dir = tmp.path().join("Restart Cast");
        std::fs::create_dir_all(&show_dir).unwrap();
        let unrelated_path = show_dir.join("unrelated.mp3");
        std::fs::write(&unrelated_path, b"unrelated-existing-audio").unwrap();

        let (feed_id, item_id) = {
            let db = Database::open(&db_path).unwrap();
            let engine = RssFeedEngine::new(cfg.clone(), db.clone(), EventBus::default())
                .with_test_allow_loopback(true);
            let added = engine
                .add_feed(AddRssFeedReq {
                    feed_url: format!("http://127.0.0.1:{}/feed.xml", addr.port()),
                    ..Default::default()
                })
                .await
                .unwrap();
            let feed_id = added["feed"]["id"].as_str().unwrap().to_string();
            let batch = engine.process_queue_batch(1).await.unwrap();
            assert_eq!(batch["failed"], 1);

            let (items, _) = db
                .list_rss_feed_items(Some(&feed_id), None, 10, 0)
                .await
                .unwrap();
            assert_eq!(items.len(), 2);
            let ep1 = items.iter().find(|it| it.item_guid == "ep-1").unwrap();
            assert_eq!(ep1.status, "failed");
            let item_id = ep1.id.clone();

            let part_path = tmp
                .path()
                .join(".staging")
                .join(format!("rss-{}.part", sanitize_path_segment(&item_id)));
            assert_eq!(std::fs::read(&part_path).unwrap(), b"oldv1");
            assert!(db
                .get_kv(&format!("rss.enclosure.partial.v1.{item_id}"))
                .await
                .unwrap()
                .is_some());

            // Phase 2: Feed updates enclosure URL under the same GUID.
            phase.store(2, Ordering::SeqCst);
            let repoll = engine.poll_feed(&feed_id, false).await.unwrap();
            assert_eq!(repoll["updated_enclosures"], 1);
            assert_eq!(repoll["queued"], 1);
            assert!(db
                .get_kv(&format!("rss.enclosure.partial.v1.{item_id}"))
                .await
                .unwrap()
                .is_none());
            (feed_id, item_id)
        };

        // Reopen DB and engine (restart) and complete download of the new URL + sibling.
        let (v2_mf_id, v2_path, sibling_id, sibling_mf_id, sibling_path) = {
            let db = Database::open(&db_path).unwrap();
            let engine = RssFeedEngine::new(cfg.clone(), db.clone(), EventBus::default())
                .with_test_allow_loopback(true);
            let batch = engine.process_queue_batch(2).await.unwrap();
            assert_eq!(batch["succeeded"], 2);
            assert!(!v2_saw_range.load(Ordering::SeqCst));
            assert_eq!(v2_hits.load(Ordering::SeqCst), 1);

            let item = db.get_rss_feed_item(&item_id).await.unwrap().unwrap();
            assert_eq!(item.status, "downloaded");
            assert_eq!(
                item.media_url,
                format!("http://127.0.0.1:{}/ep1-v2.mp3", addr.port())
            );
            let fp = PathBuf::from(item.file_path.as_ref().unwrap());
            let actual_bytes = std::fs::read(&fp).unwrap();
            assert_eq!(actual_bytes, b"new-v2-complete-payload");
            assert_eq!(
                Sha256::digest(&actual_bytes),
                Sha256::digest(b"new-v2-complete-payload")
            );
            assert_eq!(
                std::fs::read(&unrelated_path).unwrap(),
                b"unrelated-existing-audio"
            );
            let part_path = tmp
                .path()
                .join(".staging")
                .join(format!("rss-{}.part", sanitize_path_segment(&item_id)));
            assert!(!part_path.exists());

            // Replay must do no extra downloads and leave one durable visible asset per item.
            let replay_poll = engine.poll_feed(&feed_id, false).await.unwrap();
            assert_eq!(replay_poll["queued"], 0);
            let replay_batch = engine.process_queue_batch(2).await.unwrap();
            assert_eq!(replay_batch["processed"], 0);
            assert_eq!(v2_hits.load(Ordering::SeqCst), 1);

            let visible_files: Vec<_> = std::fs::read_dir(&show_dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(visible_files.len(), 3);
            assert!(visible_files.contains(&"unrelated.mp3".to_string()));

            let (all_items, _) = db
                .list_rss_feed_items(Some(&feed_id), None, 10, 0)
                .await
                .unwrap();
            let sibling = all_items
                .iter()
                .find(|it| it.item_guid == "ep-sibling")
                .unwrap();
            assert_eq!(sibling.status, "downloaded");
            let sibling_path = PathBuf::from(sibling.file_path.as_ref().unwrap());
            assert_eq!(
                std::fs::read(&sibling_path).unwrap(),
                b"sibling-intact-payload"
            );

            // Phase 3: Change ep-1 URL after prior download succeeded; old file & sibling must stay intact.
            phase.store(3, Ordering::SeqCst);
            let repoll_v3 = engine.poll_feed(&feed_id, false).await.unwrap();
            assert_eq!(repoll_v3["updated_enclosures"], 1);
            assert_eq!(repoll_v3["queued"], 1);
            let batch_v3 = engine.process_queue_batch(2).await.unwrap();
            assert_eq!(batch_v3["succeeded"], 1);

            (
                item.media_file_id.unwrap(),
                fp,
                sibling.id.clone(),
                sibling.media_file_id.clone().unwrap(),
                sibling_path,
            )
        };

        // Reopen DB and engine: prior catalog row must be superseded, old bytes intact,
        // exactly one active row per item correctly bound, and unshared sibling untouched.
        let db = Database::open(&db_path).unwrap();
        let _engine =
            RssFeedEngine::new(cfg, db.clone(), EventBus::default()).with_test_allow_loopback(true);
        let item_v3 = db.get_rss_feed_item(&item_id).await.unwrap().unwrap();
        assert_eq!(item_v3.status, "downloaded");
        assert_eq!(
            item_v3.media_url,
            format!("http://127.0.0.1:{}/ep1-v3.mp3", addr.port())
        );
        let v3_mf_id = item_v3.media_file_id.clone().unwrap();
        let v3_path = PathBuf::from(item_v3.file_path.as_ref().unwrap());
        assert_ne!(v3_mf_id, v2_mf_id);
        assert_ne!(v3_path, v2_path);
        assert_eq!(
            std::fs::read(&v3_path).unwrap(),
            b"new-v3-replacement-payload"
        );
        assert_eq!(std::fs::read(&v2_path).unwrap(), b"new-v2-complete-payload");

        let sibling_after = db.get_rss_feed_item(&sibling_id).await.unwrap().unwrap();
        assert_eq!(sibling_after.status, "downloaded");
        assert_eq!(
            sibling_after.media_file_id.as_deref(),
            Some(sibling_mf_id.as_str())
        );
        assert_eq!(
            std::fs::read(&sibling_path).unwrap(),
            b"sibling-intact-payload"
        );
        assert_eq!(
            std::fs::read(&unrelated_path).unwrap(),
            b"unrelated-existing-audio"
        );

        let feed_row = db.get_rss_feed(&feed_id).await.unwrap().unwrap();
        let catalog_item_id = feed_row.catalog_item_id.unwrap();
        let (v2_superseded, active_rows): (i64, Vec<(String, String)>) = db
            .with_conn(move |conn| {
                let sup: i64 = conn
                    .query_row(
                        "SELECT superseded FROM media_files WHERE id = ?1",
                        params![v2_mf_id],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut stmt = conn
                    .prepare(
                        "SELECT id, path FROM media_files
                         WHERE catalog_item_id = ?1 AND superseded = 0
                         ORDER BY id ASC",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(params![catalog_item_id], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok((sup, rows))
            })
            .await
            .unwrap();
        assert_eq!(v2_superseded, 1);
        assert_eq!(active_rows.len(), 2);
        assert!(active_rows.contains(&(v3_mf_id, v3_path.to_string_lossy().into_owned())));
        assert!(active_rows.contains(&(sibling_mf_id, sibling_path.to_string_lossy().into_owned())));

        server_task.abort();
    }

    #[tokio::test]
    async fn rss_loopback_interrupted_download_validator_change_and_no_validator_restart_from_zero()
    {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://127.0.0.1:{}", addr.port());

        let etag_attempt = Arc::new(AtomicUsize::new(0));
        let noval_attempt = Arc::new(AtomicUsize::new(0));
        let noval_saw_range = Arc::new(AtomicBool::new(false));
        let resume_attempt = Arc::new(AtomicUsize::new(0));
        let resume_saw_if_range = Arc::new(AtomicBool::new(false));

        let etag_srv = Arc::clone(&etag_attempt);
        let noval_srv = Arc::clone(&noval_attempt);
        let noval_range_srv = Arc::clone(&noval_saw_range);
        let resume_srv = Arc::clone(&resume_attempt);
        let resume_if_srv = Arc::clone(&resume_saw_if_range);

        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let base = base_url.clone();
                let etag_attempt = Arc::clone(&etag_srv);
                let noval_attempt = Arc::clone(&noval_srv);
                let noval_range = Arc::clone(&noval_range_srv);
                let resume_attempt = Arc::clone(&resume_srv);
                let resume_if = Arc::clone(&resume_if_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let lower = req.to_ascii_lowercase();

                    if first_line.starts_with("GET /feed.xml") {
                        let body = format!(
                            r#"<?xml version="1.0" encoding="utf-8"?>
<rss version="2.0"><channel><title>Validator Resume Cast</title>
  <item>
    <title>ETag Changed</title>
    <guid>ep-etag</guid>
    <pubDate>Wed, 15 Apr 2026 12:00:00 +0000</pubDate>
    <enclosure url="{base}/ep-etag.mp3" length="16" type="audio/mpeg" />
  </item>
  <item>
    <title>No Validator</title>
    <guid>ep-noval</guid>
    <pubDate>Thu, 16 Apr 2026 12:00:00 +0000</pubDate>
    <enclosure url="{base}/ep-noval.mp3" length="15" type="audio/mpeg" />
  </item>
  <item>
    <title>Matching Resume</title>
    <guid>ep-resume</guid>
    <pubDate>Fri, 17 Apr 2026 12:00:00 +0000</pubDate>
    <enclosure url="{base}/ep-resume.mp3" length="16" type="audio/mpeg" />
  </item>
</channel></rss>"#
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/rss+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first_line.starts_with("GET /ep-etag.mp3") {
                        let n_try = etag_attempt.fetch_add(1, Ordering::SeqCst) + 1;
                        if n_try == 1 {
                            let resp = "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nETag: \"e1\"\r\nContent-Length: 16\r\nConnection: close\r\n\r\n";
                            let _ = sock.write_all(resp.as_bytes()).await;
                            let _ = sock.write_all(b"first!").await;
                        } else if n_try == 2 && lower.contains("\r\nrange:") {
                            // Even if a server erroneously returns 206 with a changed ETag, client must reject and restart from 0.
                            let body = b"bad-splice";
                            let resp = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Type: audio/mpeg\r\nETag: \"e2\"\r\nContent-Range: bytes 6-15/16\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                            let _ = sock.write_all(body).await;
                        } else {
                            let payload = b"second-full-file";
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nETag: \"e2\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                payload.len()
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                            let _ = sock.write_all(payload).await;
                        }
                    } else if first_line.starts_with("GET /ep-noval.mp3") {
                        let n_try = noval_attempt.fetch_add(1, Ordering::SeqCst) + 1;
                        if n_try == 1 {
                            let resp = "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: 15\r\nConnection: close\r\n\r\n";
                            let _ = sock.write_all(resp.as_bytes()).await;
                            let _ = sock.write_all(b"part").await;
                        } else {
                            if lower.contains("\r\nrange:") {
                                noval_range.store(true, Ordering::SeqCst);
                            }
                            let payload = b"clean-no-val-ok";
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                payload.len()
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                            let _ = sock.write_all(payload).await;
                        }
                    } else if first_line.starts_with("GET /ep-resume.mp3") {
                        let n_try = resume_attempt.fetch_add(1, Ordering::SeqCst) + 1;
                        if n_try == 1 {
                            let resp = "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nETag: \"ok-1\"\r\nContent-Length: 16\r\nConnection: close\r\n\r\n";
                            let _ = sock.write_all(resp.as_bytes()).await;
                            let _ = sock.write_all(b"prefix").await;
                        } else {
                            if lower.contains("\r\nrange: bytes=6-")
                                && lower.contains("\r\nif-range: \"ok-1\"")
                            {
                                resume_if.store(true, Ordering::SeqCst);
                            }
                            let tail = b"-resumed!!";
                            let resp = format!(
                                "HTTP/1.1 206 Partial Content\r\nContent-Type: audio/mpeg\r\nETag: \"ok-1\"\r\nContent-Range: bytes 6-15/16\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                tail.len()
                            );
                            let _ = sock.write_all(resp.as_bytes()).await;
                            let _ = sock.write_all(tail).await;
                        }
                    }
                });
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("rss-validator-resume.db");
        let cfg = FeedsDomainConfig {
            root_path: tmp.path().to_path_buf(),
            retention_days: 0,
            ..Default::default()
        };

        let feed_id = {
            let db = Database::open(&db_path).unwrap();
            let engine = RssFeedEngine::new(cfg.clone(), db.clone(), EventBus::default())
                .with_test_allow_loopback(true);
            let added = engine
                .add_feed(AddRssFeedReq {
                    feed_url: format!("http://127.0.0.1:{}/feed.xml", addr.port()),
                    ..Default::default()
                })
                .await
                .unwrap();
            let feed_id = added["feed"]["id"].as_str().unwrap().to_string();
            let first = engine.process_queue_batch(3).await.unwrap();
            assert_eq!(first["failed"], 3);

            let (items, _) = db
                .list_rss_feed_items(Some(&feed_id), None, 10, 0)
                .await
                .unwrap();
            for it in &items {
                engine.item_action(&it.id, "retry").await.unwrap();
            }
            feed_id
        };

        // Reopen DB and engine and retry all 3 items.
        let db = Database::open(&db_path).unwrap();
        let engine =
            RssFeedEngine::new(cfg, db.clone(), EventBus::default()).with_test_allow_loopback(true);
        let second = engine.process_queue_batch(3).await.unwrap();
        assert_eq!(second["succeeded"], 3);
        assert!(!noval_saw_range.load(Ordering::SeqCst));
        assert!(resume_saw_if_range.load(Ordering::SeqCst));

        let (items, _) = db
            .list_rss_feed_items(Some(&feed_id), None, 10, 0)
            .await
            .unwrap();
        let mut expected_active = Vec::new();
        for it in items {
            assert_eq!(it.status, "downloaded");
            let fp = it.file_path.as_ref().unwrap();
            let mf_id = it.media_file_id.clone().unwrap();
            expected_active.push((mf_id, fp.clone()));
            let bytes = std::fs::read(fp).unwrap();
            let expected: &[u8] = match it.item_guid.as_str() {
                "ep-etag" => b"second-full-file",
                "ep-noval" => b"clean-no-val-ok",
                "ep-resume" => b"prefix-resumed!!",
                other => panic!("unexpected guid {other}"),
            };
            assert_eq!(bytes, expected);
            assert_eq!(Sha256::digest(&bytes), Sha256::digest(expected));
        }

        let catalog_item_id = db
            .get_rss_feed(&feed_id)
            .await
            .unwrap()
            .unwrap()
            .catalog_item_id
            .unwrap();
        let active_rows: Vec<(String, String)> = db
            .with_conn(move |conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT id, path FROM media_files
                         WHERE catalog_item_id = ?1 AND superseded = 0",
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let rows = stmt
                    .query_map(params![catalog_item_id], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))?
                    .collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(rows)
            })
            .await
            .unwrap();
        assert_eq!(active_rows.len(), 3);
        for pair in expected_active {
            assert!(active_rows.contains(&pair));
        }

        server_task.abort();
    }

    #[tokio::test]
    async fn rss_url_change_while_downloading_leaves_new_work_recoverable_and_ignores_stale_failure(
    ) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://127.0.0.1:{}", addr.port());
        let phase = Arc::new(AtomicUsize::new(1));
        let v1_started = Arc::new(Notify::new());
        let v1_release = Arc::new(Notify::new());

        let phase_srv = Arc::clone(&phase);
        let started_srv = Arc::clone(&v1_started);
        let release_srv = Arc::clone(&v1_release);

        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let base = base_url.clone();
                let phase = Arc::clone(&phase_srv);
                let started = Arc::clone(&started_srv);
                let release = Arc::clone(&release_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    if first_line.starts_with("GET /feed.xml") {
                        let (enc_url, len) = if phase.load(Ordering::SeqCst) == 1 {
                            (format!("{base}/ep1-v1.mp3"), 12)
                        } else {
                            (format!("{base}/ep1-v2.mp3"), 15)
                        };
                        let body = format!(
                            r#"<?xml version="1.0" encoding="utf-8"?>
<rss version="2.0"><channel><title>InFlight Cast</title>
  <item>
    <title>Episode One</title>
    <guid>ep-inflight</guid>
    <pubDate>Wed, 15 Apr 2026 12:00:00 +0000</pubDate>
    <enclosure url="{enc_url}" length="{len}" type="audio/mpeg" />
  </item>
</channel></rss>"#
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/rss+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first_line.starts_with("GET /ep1-v1.mp3") {
                        started.notify_one();
                        release.notified().await;
                        let resp = "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first_line.starts_with("GET /ep1-v2.mp3") {
                        let payload = b"v2-after-flight";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(payload).await;
                    }
                });
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let cfg = FeedsDomainConfig {
            root_path: tmp.path().to_path_buf(),
            retention_days: 0,
            ..Default::default()
        };
        let engine =
            RssFeedEngine::new(cfg, db.clone(), EventBus::default()).with_test_allow_loopback(true);
        let added = engine
            .add_feed(AddRssFeedReq {
                feed_url: format!("http://127.0.0.1:{}/feed.xml", addr.port()),
                ..Default::default()
            })
            .await
            .unwrap();
        let feed_id = added["feed"]["id"].as_str().unwrap().to_string();
        let (items, _) = db
            .list_rss_feed_items(Some(&feed_id), None, 10, 0)
            .await
            .unwrap();
        let item_id = items[0].id.clone();

        let eng_bg = engine.clone();
        let dl_handle = tokio::spawn(async move { eng_bg.process_queue_batch(1).await.unwrap() });
        v1_started.notified().await;

        let mid = db.get_rss_feed_item(&item_id).await.unwrap().unwrap();
        assert_eq!(mid.status, "downloading");

        phase.store(2, Ordering::SeqCst);
        let repoll = engine.poll_feed(&feed_id, false).await.unwrap();
        assert_eq!(repoll["updated_enclosures"], 1);
        assert_eq!(repoll["queued"], 1);

        v1_release.notify_one();
        let first_batch = dl_handle.await.unwrap();
        assert_eq!(first_batch["failed"], 1);

        // Stale v1 failure must not mark the new v2 URL as failed or leave it stuck downloading.
        let after_stale = db.get_rss_feed_item(&item_id).await.unwrap().unwrap();
        assert_eq!(after_stale.status, "queued");
        assert_eq!(
            after_stale.media_url,
            format!("http://127.0.0.1:{}/ep1-v2.mp3", addr.port())
        );

        let second_batch = engine.process_queue_batch(1).await.unwrap();
        assert_eq!(second_batch["succeeded"], 1);
        let done = db.get_rss_feed_item(&item_id).await.unwrap().unwrap();
        assert_eq!(done.status, "downloaded");
        assert_eq!(
            std::fs::read(done.file_path.as_ref().unwrap()).unwrap(),
            b"v2-after-flight"
        );

        server_task.abort();
    }

    #[tokio::test]
    async fn rss_publication_protects_occupied_paths_rejects_symlinks_and_idempotent_retry() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base_url = format!("http://127.0.0.1:{}", addr.port());

        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let base = base_url.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    if first_line.starts_with("GET /feed.xml") {
                        let body = format!(
                            r#"<?xml version="1.0" encoding="utf-8"?>
<rss version="2.0"><channel><title>Safe Pub Cast</title>
  <item>
    <title>Episode One</title>
    <guid>ep-safe-1</guid>
    <pubDate>Wed, 15 Apr 2026 12:00:00 +0000</pubDate>
    <enclosure url="{base}/ep1.mp3" length="14" type="audio/mpeg" />
  </item>
</channel></rss>"#
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/rss+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first_line.starts_with("GET /sym.xml") {
                        let body = format!(
                            r#"<?xml version="1.0" encoding="utf-8"?>
<rss version="2.0"><channel><title>Symlink Show</title>
  <item>
    <title>Episode One</title>
    <guid>ep-sym-1</guid>
    <pubDate>Wed, 15 Apr 2026 12:00:00 +0000</pubDate>
    <enclosure url="{base}/ep1.mp3" length="14" type="audio/mpeg" />
  </item>
</channel></rss>"#
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/rss+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first_line.starts_with("GET /ep1.mp3") {
                        let payload = b"safe-pub-bytes";
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(payload).await;
                    }
                });
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("library");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let show_dir = root.join("Safe Pub Cast");
        std::fs::create_dir_all(&show_dir).unwrap();
        let occupant = show_dir.join("2026-04-15 - Episode One.mp3");
        std::fs::write(&occupant, b"unrelated-occupant").unwrap();

        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, root.join("Symlink Show")).unwrap();

        let db = Database::open_in_memory().unwrap();
        let cfg = FeedsDomainConfig {
            root_path: root.clone(),
            retention_days: 0,
            ..Default::default()
        };
        let engine =
            RssFeedEngine::new(cfg, db.clone(), EventBus::default()).with_test_allow_loopback(true);

        // 1. Occupied rendered path must stay unmodified and new asset gets a unique path.
        let added = engine
            .add_feed(AddRssFeedReq {
                feed_url: format!("http://127.0.0.1:{}/feed.xml", addr.port()),
                ..Default::default()
            })
            .await
            .unwrap();
        let feed_id = added["feed"]["id"].as_str().unwrap().to_string();
        assert_eq!(engine.process_queue_batch(2).await.unwrap()["succeeded"], 1);
        assert_eq!(std::fs::read(&occupant).unwrap(), b"unrelated-occupant");

        let (items, _) = db
            .list_rss_feed_items(Some(&feed_id), None, 10, 0)
            .await
            .unwrap();
        let published_path = PathBuf::from(items[0].file_path.as_ref().unwrap());
        assert_ne!(published_path, occupant);
        assert_eq!(std::fs::read(&published_path).unwrap(), b"safe-pub-bytes");

        // 2. Retrying the same item/URL/payload reuses the published path without duplicate files.
        engine.item_action(&items[0].id, "retry").await.unwrap();
        assert_eq!(engine.process_queue_batch(2).await.unwrap()["succeeded"], 1);
        let retried = db.get_rss_feed_item(&items[0].id).await.unwrap().unwrap();
        assert_eq!(
            PathBuf::from(retried.file_path.as_ref().unwrap()),
            published_path
        );
        let dir_files: Vec<_> = std::fs::read_dir(&show_dir).unwrap().collect();
        assert_eq!(dir_files.len(), 2);

        // 3. Symlink in directory ancestry is rejected with no dangling media_files row.
        #[cfg(unix)]
        {
            let before_media = db.list_media_files(None).await.unwrap().len();
            let sym_added = engine
                .add_feed(AddRssFeedReq {
                    feed_url: format!("http://127.0.0.1:{}/sym.xml", addr.port()),
                    ..Default::default()
                })
                .await
                .unwrap();
            let sym_feed_id = sym_added["feed"]["id"].as_str().unwrap().to_string();
            let sym_batch = engine.process_queue_batch(2).await.unwrap();
            assert_eq!(sym_batch["failed"], 1);
            let (sym_items, _) = db
                .list_rss_feed_items(Some(&sym_feed_id), None, 10, 0)
                .await
                .unwrap();
            assert_eq!(sym_items[0].status, "failed");
            assert_eq!(db.list_media_files(None).await.unwrap().len(), before_media);
            assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        }

        server_task.abort();
    }

    fn make_pcm_wav(freq_hz: u32, duration_ms: u32) -> Vec<u8> {
        let sample_rate: u32 = 8000;
        let channels: u16 = 1;
        let bits_per_sample: u16 = 16;
        let num_samples = (sample_rate as usize * duration_ms as usize) / 1000;
        let data_len = (num_samples * 2) as u32;
        let byte_rate = sample_rate * u32::from(channels) * u32::from(bits_per_sample / 8);
        let block_align = channels * (bits_per_sample / 8);
        let mut out = Vec::with_capacity(44 + data_len as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_len).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&channels.to_le_bytes());
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&byte_rate.to_le_bytes());
        out.extend_from_slice(&block_align.to_le_bytes());
        out.extend_from_slice(&bits_per_sample.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        let period = (sample_rate / freq_hz.max(1)).max(2);
        for i in 0..num_samples {
            let sample: i16 = if (i as u32 % period) < (period / 2) {
                12_000
            } else {
                -12_000
            };
            out.extend_from_slice(&sample.to_le_bytes());
        }
        out
    }

    fn assert_valid_pcm_wav(path: &Path, expected_bytes: &[u8]) {
        let actual = std::fs::read(path).unwrap();
        assert_eq!(actual, expected_bytes);
        assert_eq!(Sha256::digest(&actual), Sha256::digest(expected_bytes));
        assert!(actual.len() > 44);
        assert_eq!(&actual[0..4], b"RIFF");
        assert_eq!(
            u32::from_le_bytes(actual[4..8].try_into().unwrap()) as usize + 8,
            actual.len()
        );
        assert_eq!(&actual[8..12], b"WAVE");
        assert_eq!(&actual[12..16], b"fmt ");
        assert_eq!(u32::from_le_bytes(actual[16..20].try_into().unwrap()), 16);
        assert_eq!(u16::from_le_bytes(actual[20..22].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(actual[22..24].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(actual[24..28].try_into().unwrap()), 8000);
        assert_eq!(u16::from_le_bytes(actual[34..36].try_into().unwrap()), 16);
        assert_eq!(&actual[36..40], b"data");
        assert_eq!(
            u32::from_le_bytes(actual[40..44].try_into().unwrap()) as usize,
            actual.len() - 44
        );
        assert!(actual[44..]
            .as_chunks::<2>()
            .0
            .iter()
            .any(|c| i16::from_le_bytes([c[0], c[1]]) != 0));

        if let Ok(out) = std::process::Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=format_name:stream=codec_type,codec_name,sample_rate,channels",
                "-of",
                "json",
            ])
            .arg(path)
            .output()
        {
            assert!(
                out.status.success(),
                "ffprobe failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let probed: Value = serde_json::from_slice(&out.stdout).unwrap();
            assert_eq!(probed["format"]["format_name"], "wav");
            assert_eq!(probed["streams"][0]["codec_type"], "audio");
            assert_eq!(probed["streams"][0]["codec_name"], "pcm_s16le");
            assert_eq!(probed["streams"][0]["sample_rate"], "8000");
            assert_eq!(probed["streams"][0]["channels"], 1);
        }
    }

    #[tokio::test]
    async fn rss_loopback_interrupted_wav_url_etag_change_reopen_progress_and_auth_isolation() {
        use monarr_db::WatchProgressRow;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let v1_wav = Arc::new(make_pcm_wav(440, 100));
        let v2_wav = Arc::new(make_pcm_wav(880, 150));
        let sib_wav = Arc::new(make_pcm_wav(660, 100));
        let v1_prefix_len = 200usize;
        assert_ne!(&v1_wav[..v1_prefix_len], &v2_wav[..v1_prefix_len]);

        let listener_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_a = listener_a.local_addr().unwrap();
        let origin_a = format!("http://127.0.0.1:{}", addr_a.port());

        let listener_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr_b = listener_b.local_addr().unwrap();
        let origin_b = format!("http://127.0.0.1:{}", addr_b.port());

        let phase = Arc::new(AtomicUsize::new(1));
        let sib_hits = Arc::new(AtomicUsize::new(0));
        let v2_hits = Arc::new(AtomicUsize::new(0));
        let v2_leaked = Arc::new(AtomicBool::new(false));

        let phase_a = Arc::clone(&phase);
        let sib_hits_a = Arc::clone(&sib_hits);
        let v1_srv = Arc::clone(&v1_wav);
        let sib_srv = Arc::clone(&sib_wav);
        let v2_len = v2_wav.len();
        let origin_a_srv = origin_a.clone();
        let origin_b_srv = origin_b.clone();

        let server_a = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener_a.accept().await else {
                    break;
                };
                let phase = Arc::clone(&phase_a);
                let sib_hits = Arc::clone(&sib_hits_a);
                let v1_bytes = Arc::clone(&v1_srv);
                let sib_bytes = Arc::clone(&sib_srv);
                let oa = origin_a_srv.clone();
                let ob = origin_b_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");

                    if first_line.starts_with("GET /feed.xml") {
                        let (etag, enc_url, enc_len) = if phase.load(Ordering::SeqCst) == 1 {
                            (
                                "\"feed-v1\"",
                                format!("{oa}/ep1-v1.wav?token=ep1-private-secret"),
                                v1_bytes.len(),
                            )
                        } else {
                            ("\"feed-v2\"", format!("{ob}/ep1-v2.wav"), v2_len)
                        };
                        let sib_url = format!("{oa}/ep-sibling.wav?token=sib-private-secret");
                        let body = format!(
                            r#"<?xml version="1.0" encoding="utf-8"?>
<rss version="2.0"><channel><title>Progress Replay Cast</title>
  <item>
    <title>Episode One</title>
    <guid>ep-wav-1</guid>
    <pubDate>Wed, 15 Apr 2026 12:00:00 +0000</pubDate>
    <enclosure url="{enc_url}" length="{enc_len}" type="audio/wav" />
  </item>
  <item>
    <title>Sibling Episode</title>
    <guid>ep-wav-sibling</guid>
    <pubDate>Tue, 14 Apr 2026 12:00:00 +0000</pubDate>
    <enclosure url="{sib_url}" length="{}" type="audio/wav" />
  </item>
</channel></rss>"#,
                            sib_bytes.len()
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/rss+xml\r\nETag: {etag}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first_line.starts_with("GET /ep1-v1.wav") {
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nETag: \"enc-v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            v1_bytes.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(&v1_bytes[..v1_prefix_len]).await;
                    } else if first_line.starts_with("GET /ep-sibling.wav") {
                        sib_hits.fetch_add(1, Ordering::SeqCst);
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nETag: \"enc-sib\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            sib_bytes.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(&sib_bytes).await;
                    }
                });
            }
        });

        let v2_hits_b = Arc::clone(&v2_hits);
        let v2_leaked_b = Arc::clone(&v2_leaked);
        let v2_srv = Arc::clone(&v2_wav);
        let server_b = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener_b.accept().await else {
                    break;
                };
                let v2_hits = Arc::clone(&v2_hits_b);
                let v2_leaked = Arc::clone(&v2_leaked_b);
                let v2_bytes = Arc::clone(&v2_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let lower = req.to_ascii_lowercase();
                    if first_line.starts_with("GET /ep1-v2.wav") {
                        v2_hits.fetch_add(1, Ordering::SeqCst);
                        if lower.contains("\r\nrange:")
                            || lower.contains("\r\nif-range:")
                            || lower.contains("\r\nauthorization:")
                            || lower.contains("\r\ncookie:")
                            || lower.contains("ep1-private-secret")
                            || lower.contains("feed-private-secret")
                            || lower.contains("sib-private-secret")
                        {
                            v2_leaked.store(true, Ordering::SeqCst);
                        }
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/wav\r\nETag: \"enc-v2\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            v2_bytes.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(&v2_bytes).await;
                    }
                });
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("rss-p14d.db");
        let cfg = FeedsDomainConfig {
            root_path: tmp.path().to_path_buf(),
            retention_days: 0,
            ..Default::default()
        };

        let (feed_id, ep1_id, sib_id, sib_mf_id) = {
            let db = Database::open(&db_path).unwrap();
            let engine = RssFeedEngine::new(cfg.clone(), db.clone(), EventBus::default())
                .with_test_allow_loopback(true);
            let added = engine
                .add_feed(AddRssFeedReq {
                    feed_url: format!("{origin_a}/feed.xml?token=feed-private-secret"),
                    ..Default::default()
                })
                .await
                .unwrap();
            let feed_id = added["feed"]["id"].as_str().unwrap().to_string();

            let batch = engine.process_queue_batch(2).await.unwrap();
            assert_eq!(batch["processed"], 2);
            assert_eq!(batch["failed"], 1);
            assert_eq!(batch["succeeded"], 1);

            let (items, _) = db
                .list_rss_feed_items(Some(&feed_id), None, 10, 0)
                .await
                .unwrap();
            let ep1 = items.iter().find(|i| i.item_guid == "ep-wav-1").unwrap();
            let sib = items
                .iter()
                .find(|i| i.item_guid == "ep-wav-sibling")
                .unwrap();
            assert_eq!(ep1.status, "failed");
            assert_eq!(sib.status, "downloaded");
            let sib_mf_id = sib.media_file_id.clone().unwrap();
            let sib_path = PathBuf::from(sib.file_path.as_ref().unwrap());
            assert_eq!(sib_path.extension().and_then(|e| e.to_str()), Some("wav"));
            assert_valid_pcm_wav(&sib_path, &sib_wav);

            let part_path = tmp
                .path()
                .join(".staging")
                .join(format!("rss-{}.part", sanitize_path_segment(&ep1.id)));
            assert_eq!(std::fs::read(&part_path).unwrap(), &v1_wav[..v1_prefix_len]);
            let partial_kv = db
                .get_kv(&format!("rss.enclosure.partial.v1.{}", ep1.id))
                .await
                .unwrap()
                .unwrap();
            assert!(!partial_kv.to_string().contains("ep1-private-secret"));

            // Seed preexisting per-episode/user playback progress on the sibling episode.
            let now = Utc::now();
            db.upsert_watch_progress(&WatchProgressRow {
                media_file_id: sib_mf_id.clone(),
                profile_name: "alice".into(),
                position_secs: 0.05,
                duration_secs: 0.10,
                completed: false,
                updated_at: now,
            })
            .await
            .unwrap();
            db.upsert_watch_progress(&WatchProgressRow {
                media_file_id: sib_mf_id.clone(),
                profile_name: "bob".into(),
                position_secs: 0.10,
                duration_secs: 0.10,
                completed: true,
                updated_at: now,
            })
            .await
            .unwrap();

            (feed_id, ep1.id.clone(), sib.id.clone(), sib_mf_id)
        };

        // Switch to changed origin B + changed ETag/validator, reopen DB, re-poll, and download.
        phase.store(2, Ordering::SeqCst);
        let db = Database::open(&db_path).unwrap();
        let engine =
            RssFeedEngine::new(cfg, db.clone(), EventBus::default()).with_test_allow_loopback(true);

        let repoll = engine.poll_feed(&feed_id, false).await.unwrap();
        assert_eq!(repoll["updated_enclosures"], 1);
        assert_eq!(repoll["queued"], 1);
        assert!(db
            .get_kv(&format!("rss.enclosure.partial.v1.{ep1_id}"))
            .await
            .unwrap()
            .is_none());

        let batch2 = engine.process_queue_batch(2).await.unwrap();
        assert_eq!(batch2["processed"], 1);
        assert_eq!(batch2["succeeded"], 1);
        assert_eq!(v2_hits.load(Ordering::SeqCst), 1);
        assert!(!v2_leaked.load(Ordering::SeqCst));

        let ep1_done = db.get_rss_feed_item(&ep1_id).await.unwrap().unwrap();
        assert_eq!(ep1_done.status, "downloaded");
        assert_eq!(ep1_done.media_url, format!("{origin_b}/ep1-v2.wav"));
        let ep1_path = PathBuf::from(ep1_done.file_path.as_ref().unwrap());
        assert_eq!(ep1_path.extension().and_then(|e| e.to_str()), Some("wav"));
        assert!(!std::fs::read(&ep1_path)
            .unwrap()
            .starts_with(&v1_wav[..v1_prefix_len]));
        assert_valid_pcm_wav(&ep1_path, &v2_wav);

        // Repeat poll/queue must be a no-op with no duplicate files.
        let repeat_poll = engine.poll_feed(&feed_id, false).await.unwrap();
        assert_eq!(repeat_poll["queued"], 0);
        let repeat_batch = engine.process_queue_batch(2).await.unwrap();
        assert_eq!(repeat_batch["processed"], 0);
        assert_eq!(v2_hits.load(Ordering::SeqCst), 1);
        assert_eq!(sib_hits.load(Ordering::SeqCst), 1);

        let show_dir = tmp.path().join("Progress Replay Cast");
        let files: Vec<_> = std::fs::read_dir(&show_dir).unwrap().collect();
        assert_eq!(files.len(), 2);

        // Preexisting per-episode/user progress survives DB reopen, URL/ETag change, and replay.
        let alice = db
            .get_watch_progress(&sib_mf_id, "alice")
            .await
            .unwrap()
            .unwrap();
        assert!((alice.position_secs - 0.05).abs() < 1e-6);
        assert!(!alice.completed);
        let bob = db
            .get_watch_progress(&sib_mf_id, "bob")
            .await
            .unwrap()
            .unwrap();
        assert!((bob.position_secs - 0.10).abs() < 1e-6);
        assert!(bob.completed);

        // Public history and catalog metadata must never expose private auth tokens.
        for item_id in [&ep1_id, &sib_id] {
            let hist = db
                .get_kv(&format!("rss.enclosure.history.v1.{item_id}"))
                .await
                .unwrap()
                .unwrap()
                .to_string();
            assert!(!hist.contains("ep1-private-secret"));
            assert!(!hist.contains("sib-private-secret"));
            assert!(!hist.contains("feed-private-secret"));
        }
        let feed_row = db.get_rss_feed(&feed_id).await.unwrap().unwrap();
        let cat_id = feed_row.catalog_item_id.unwrap();
        let cat_meta: String = db
            .with_conn(move |conn| {
                conn.query_row(
                    "SELECT metadata_json FROM catalog_items WHERE id = ?1",
                    params![cat_id],
                    |r| r.get(0),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();
        assert!(!cat_meta.contains("feed-private-secret"));

        server_a.abort();
        server_b.abort();
    }

    #[tokio::test]
    async fn portable_opml_round_trip_filters_private_fields_escapes_xml_and_preserves_existing_state(
    ) {
        use monarr_db::WatchProgressRow;

        let tmp = tempfile::tempdir().unwrap();
        let db_orig = Database::open_in_memory().unwrap();
        let cfg = FeedsDomainConfig {
            root_path: tmp.path().to_path_buf(),
            retention_days: 0,
            ..Default::default()
        };
        let engine_orig = RssFeedEngine::new(cfg.clone(), db_orig.clone(), EventBus::default());

        // Seed an existing enabled subscription with custom output settings and watch progress.
        let portable_url = "https://feeds.example.com/shows/rock&roll/feed.xml";
        let existing_id = format!(
            "rss-{}",
            &hex::encode(Sha256::digest(portable_url.as_bytes()))[..16]
        );
        let existing_row = db_orig
            .upsert_rss_feed(&NewRssFeedInput {
                id: existing_id.clone(),
                title: "My Secret Enabled Show".into(),
                feed_url: portable_url.into(),
                feed_kind: "podcast".into(),
                enabled: true,
                output_root: Some(tmp.path().to_string_lossy().into_owned()),
                folder_template: Some("{channel}".into()),
                filename_template: Some("{title}".into()),
                description: Some("Private local notes".into()),
                retention_days: Some(30),
                max_items_keep: Some(10),
                poll_interval_secs: 900,
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(existing_row.enabled);

        // Seed a catalog parent, downloaded item, media_file, and watch progress on the existing subscription.
        let now = Utc::now();
        let existing_cat_id = format!("rss-feed-{existing_id}");
        let existing_root = tmp.path().join("My Secret Enabled Show");
        let existing_ep_path = existing_root.join("ep1.mp3");
        db_orig
            .upsert_catalog_item(&CatalogItem {
                id: existing_cat_id.clone(),
                kind: MediaKind::ChannelFeed,
                title: "My Secret Enabled Show".into(),
                year: None,
                external_id: Some(existing_id.clone()),
                monitored: true,
                quality_profile: "feeds-audio".into(),
                root_path: existing_root,
                status: "continuing".into(),
                metadata_json: json!({
                    "source": "rss",
                    "feed_id": existing_id,
                }),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        db_orig
            .set_rss_feed_catalog_item(&existing_id, &existing_cat_id)
            .await
            .unwrap();
        let seeded_mf_id = db_orig
            .insert_media_file(&MediaFileEntry {
                id: "mf-existing-1".into(),
                catalog_item_id: existing_cat_id.clone(),
                path: existing_ep_path.clone(),
                size_bytes: 4096,
                dev: 0,
                ino: 0,
                quality_label: "rss".into(),
                score: 100,
                source_info_hash: None,
                imported_at: now,
            })
            .await
            .unwrap();
        assert_eq!(seeded_mf_id, "mf-existing-1");

        db_orig
            .upsert_rss_feed_item_discovered(&NewRssFeedItemInput {
                id: "rssi-existing-1".into(),
                feed_id: existing_id.clone(),
                item_guid: "ep-1".into(),
                title: "Episode 1".into(),
                media_url: "https://feeds.example.com/shows/rock&roll/ep1.mp3".into(),
                status: "downloaded".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        db_orig
            .mark_rss_item_downloaded(
                "rssi-existing-1",
                Some("mf-existing-1"),
                &existing_ep_path.to_string_lossy(),
                4096,
            )
            .await
            .unwrap();
        db_orig
            .upsert_watch_progress(&WatchProgressRow {
                media_file_id: "mf-existing-1".into(),
                profile_name: "alice".into(),
                position_secs: 42.5,
                duration_secs: 100.0,
                completed: false,
                updated_at: now,
            })
            .await
            .unwrap();

        // Plant non-portable / private feeds that must be omitted from export.
        let planted_private_urls = [
            "https://private.example.com/feed.xml?token=super-secret-token",
            "https://alice:hunter2@feeds.example.com/auth.xml",
            "https://feeds.example.com/private/a1b2c3d4e5f60718293a4b5c6d7e8f90/rss.xml",
            "http://127.0.0.1:9000/local.xml",
        ];
        for (idx, url) in planted_private_urls.iter().enumerate() {
            db_orig
                .upsert_rss_feed(&NewRssFeedInput {
                    id: format!("rss-priv-{idx}"),
                    title: format!("Private Feed {idx}"),
                    feed_url: (*url).into(),
                    feed_kind: "podcast".into(),
                    enabled: true,
                    description: Some("Secret description".into()),
                    poll_interval_secs: 300,
                    ..Default::default()
                })
                .await
                .unwrap();
        }

        // Export bounded complete snapshot; private feeds omitted, XML escaped, neutral titles.
        let exported = engine_orig.export_opml().await.unwrap();
        assert_eq!(exported["count"], 1);
        assert_eq!(exported["omitted"], 4);
        let exported_xml = exported["xml"].as_str().unwrap();
        assert!(exported_xml.contains("rock&amp;roll/feed.xml"));
        assert!(exported_xml.contains("title=\"Feed 1\""));
        for leaked in [
            "My Secret Enabled Show",
            "Private local notes",
            "super-secret-token",
            "hunter2",
            "127.0.0.1",
            "a1b2c3d4e5f60718293a4b5c6d7e8f90",
            "Secret description",
        ] {
            assert!(!exported_xml.contains(leaked), "export leaked {leaked}");
        }

        // Import into a fresh DB with XML special chars, duplicate URL, and planted private fields.
        let fresh_db = Database::open_in_memory().unwrap();
        let fresh_engine = RssFeedEngine::new(cfg.clone(), fresh_db.clone(), EventBus::default());
        let import_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<opml version="2.0">
  <head><title>Untrusted OPML &amp; Export</title></head>
  <body>
    <outline type="rss" text="Untrusted &amp; Title" title="My &lt;Private&gt; Show" description="Secret &quot;desc&quot;" xmlUrl="https://feeds.example.com/shows/rock&amp;roll/feed.xml" />
    <outline type="rss" text="Duplicate" xmlUrl="https://feeds.example.com/shows/rock&amp;roll/feed.xml" />
    <outline type="rss" text="Bob &amp; Alice &apos;Live&apos;" title="Bob &amp; Alice" description="Do not store" xmlUrl="https://feeds.example.org/podcasts/daily-news/rss.xml" />
    <outline type="rss" text="Query Secret" xmlUrl="https://feeds.example.com/feed.xml?token=leak-token" />
    <outline type="rss" text="Fragment" xmlUrl="https://feeds.example.com/feed.xml#frag" />
    <outline type="rss" text="Userinfo" xmlUrl="https://bob:secretpass@feeds.example.com/feed.xml" />
    <outline type="rss" text="Sensitive Path" xmlUrl="https://feeds.example.com/auth/feed.xml" />
    <outline type="rss" text="Opaque UUID" xmlUrl="https://feeds.example.com/s/550e8400-e29b-41d4-a716-446655440000/rss.xml" />
    <outline type="rss" text="Private IP" xmlUrl="http://192.168.1.50/rss.xml" />
    <outline type="rss" text="Localhost" xmlUrl="http://localhost/feed.xml" />
  </body>
</opml>"#;

        // Dry-run returns exact 4-key summary and writes nothing.
        let dry = fresh_engine
            .portable_opml_import(import_xml, false)
            .await
            .unwrap();
        let dry_obj = dry.as_object().unwrap();
        assert_eq!(dry_obj.len(), 4);
        assert_eq!(dry["dry_run"], true);
        assert_eq!(dry["count"], 2);
        assert_eq!(dry["omitted"], 7);
        assert_eq!(dry["inserted"], 0);
        assert_eq!(fresh_db.list_rss_feeds(None, 50, 0).await.unwrap().1, 0);

        // Apply inserts new subscriptions disabled with synthetic neutral titles and no descriptions.
        let applied = fresh_engine
            .portable_opml_import(import_xml, true)
            .await
            .unwrap();
        assert_eq!(applied["dry_run"], false);
        assert_eq!(applied["count"], 2);
        assert_eq!(applied["omitted"], 7);
        assert_eq!(applied["inserted"], 2);

        let (fresh_feeds, fresh_total) = fresh_db.list_rss_feeds(None, 50, 0).await.unwrap();
        assert_eq!(fresh_total, 2);
        for feed in &fresh_feeds {
            assert!(!feed.enabled, "imported feed must start disabled");
            assert!(feed.description.is_none());
            assert!(feed.artwork_url.is_none());
            assert!(feed.title.starts_with("Feed "));
            assert!(!feed.title.contains("Untrusted"));
            assert!(!feed.title.contains("Bob"));
        }

        // Round-trip export from fresh DB -> import into original DB preserves existing enabled state,
        // output settings, and watch progress while adding the 1 new feed disabled.
        let reexported = fresh_engine.export_opml().await.unwrap();
        assert_eq!(reexported["count"], 2);
        assert_eq!(reexported["omitted"], 0);
        let reexported_xml = reexported["xml"].as_str().unwrap();

        let merge_res = engine_orig
            .portable_opml_import(reexported_xml, true)
            .await
            .unwrap();
        assert_eq!(merge_res["dry_run"], false);
        assert_eq!(merge_res["count"], 2);
        assert_eq!(merge_res["omitted"], 0);
        assert_eq!(merge_res["inserted"], 1);

        // Repeated safe import is a no-op.
        let repeat_res = engine_orig
            .portable_opml_import(reexported_xml, true)
            .await
            .unwrap();
        assert_eq!(repeat_res["inserted"], 0);

        let preserved = db_orig.get_rss_feed(&existing_id).await.unwrap().unwrap();
        assert!(preserved.enabled);
        assert_eq!(preserved.title, "My Secret Enabled Show");
        assert_eq!(
            preserved.output_root.as_deref(),
            Some(tmp.path().to_string_lossy().as_ref())
        );
        assert_eq!(preserved.folder_template.as_deref(), Some("{channel}"));
        assert_eq!(preserved.filename_template.as_deref(), Some("{title}"));
        assert_eq!(preserved.retention_days, Some(30));
        assert_eq!(preserved.max_items_keep, Some(10));
        assert_eq!(preserved.poll_interval_secs, 900);
        assert_eq!(
            preserved.catalog_item_id.as_deref(),
            Some(existing_cat_id.as_str())
        );

        let preserved_item = db_orig
            .get_rss_feed_item("rssi-existing-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(preserved_item.status, "downloaded");
        assert_eq!(
            preserved_item.media_file_id.as_deref(),
            Some("mf-existing-1")
        );
        assert_eq!(
            preserved_item.file_path.as_deref(),
            Some(existing_ep_path.to_string_lossy().as_ref())
        );

        let progress = db_orig
            .get_watch_progress("mf-existing-1", "alice")
            .await
            .unwrap()
            .unwrap();
        assert!((progress.position_secs - 42.5).abs() < 1e-6);
        assert!(!progress.completed);

        let new_id = format!(
            "rss-{}",
            &hex::encode(Sha256::digest(
                b"https://feeds.example.org/podcasts/daily-news/rss.xml"
            ))[..16]
        );
        let newly_added = db_orig.get_rss_feed(&new_id).await.unwrap().unwrap();
        assert!(!newly_added.enabled);
    }

    #[tokio::test]
    async fn portable_opml_rejects_malformed_truncated_and_oversized_without_writes() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let cfg = FeedsDomainConfig {
            root_path: tmp.path().to_path_buf(),
            retention_days: 0,
            ..Default::default()
        };
        let engine = RssFeedEngine::new(cfg, db.clone(), EventBus::default());

        let malformed_cases = [
            "",
            "<rss version=\"2.0\"><channel /></rss>",
            "<opml version=\"2.0\"><head /></opml>",
            "<opml version=\"2.0\"><body><outline xmlUrl=\"https://feeds.example.com/secret-url.xml\" />",
            "<opml version=\"2.0\"><body><outline xmlUrl=\"https://feeds.example.com/secret-url.xml\" /></bad>",
        ];
        for bad_xml in malformed_cases {
            let err = engine
                .portable_opml_import(bad_xml, true)
                .await
                .unwrap_err();
            assert!(!err.to_string().contains("secret-url.xml"));
        }

        // Exceeding MAX_OPML_OUTLINES must fail without writing any rows.
        let mut too_many = String::from("<opml version=\"2.0\"><body>");
        for i in 0..=MAX_OPML_OUTLINES {
            too_many.push_str(&format!(
                "<outline type=\"rss\" xmlUrl=\"https://feeds.example.com/show-{i}/feed.xml\" />"
            ));
        }
        too_many.push_str("</body></opml>");
        assert!(engine.portable_opml_import(&too_many, true).await.is_err());

        // Oversized payload must fail without writing any rows.
        let oversized = "x".repeat(MAX_OPML_BODY_BYTES + 1);
        assert!(engine.portable_opml_import(&oversized, true).await.is_err());

        assert_eq!(db.list_rss_feeds(None, 50, 0).await.unwrap().1, 0);

        // Export must also fail safely when DB exceeds MAX_OPML_OUTLINES.
        db.with_conn(|conn| {
            let now = Utc::now().to_rfc3339();
            for i in 0..=MAX_OPML_OUTLINES {
                conn.execute(
                    "INSERT INTO rss_feeds (id, title, feed_url, feed_kind, enabled, poll_interval_secs, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 'podcast', 0, 900, ?4, ?4)",
                    params![
                        format!("rss-cap-{i}"),
                        format!("Feed {i}"),
                        format!("https://feeds.example.com/show-{i}/feed.xml"),
                        now,
                    ],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            }
            Ok(())
        })
        .await
        .unwrap();
        assert!(engine.export_opml().await.is_err());
    }

    #[tokio::test]
    async fn rss_resume_rejects_missing_content_range_and_tampered_part_digest_fail_closed() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::AsyncReadExt;

        let tmp = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let cfg = FeedsDomainConfig {
            root_path: tmp.path().to_path_buf(),
            retention_days: 0,
            ..Default::default()
        };
        let engine =
            RssFeedEngine::new(cfg, db.clone(), EventBus::default()).with_test_allow_loopback(true);

        let full_payload = b"COMPLETE-ENCLOSURE-PAYLOAD-0123456789";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let missing_cr_hits = Arc::new(AtomicUsize::new(0));
        let tampered_hits = Arc::new(AtomicUsize::new(0));
        let mc_srv = Arc::clone(&missing_cr_hits);
        let tp_srv = Arc::clone(&tampered_hits);
        let server = tokio::spawn(async move {
            for _ in 0..8 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let first_line = req.lines().next().unwrap_or("");
                let lower = req.to_ascii_lowercase();
                if first_line.starts_with("GET /missing-cr.mp3") {
                    let hit = mc_srv.fetch_add(1, Ordering::SeqCst) + 1;
                    if hit == 1 {
                        // Truncated 200 to establish valid partial state + sha256.
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nETag: \"cr-v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            full_payload.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(&full_payload[..10]).await;
                    } else if hit == 2 && lower.contains("\r\nrange:") {
                        // RFC-invalid 206 missing Content-Range must be rejected fail-closed.
                        let bad_splice = b"POISON-BYTES";
                        let hdr = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Type: audio/mpeg\r\nETag: \"cr-v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            bad_splice.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(bad_splice).await;
                    } else {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nETag: \"cr-v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            full_payload.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(full_payload).await;
                    }
                } else if first_line.starts_with("GET /tampered-part.mp3") {
                    let hit = tp_srv.fetch_add(1, Ordering::SeqCst) + 1;
                    if hit == 1 {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nETag: \"tp-v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            full_payload.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(&full_payload[..10]).await;
                    } else {
                        // Must NOT send Range after local .part digest mismatch!
                        assert!(
                            !lower.contains("\r\nrange:"),
                            "tampered .part file must never send Range resume header"
                        );
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nETag: \"tp-v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            full_payload.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(full_payload).await;
                    }
                }
            }
        });

        let feed = db
            .upsert_rss_feed(&NewRssFeedInput {
                id: "feed-resume-fence".into(),
                title: "Resume Fence Pod".into(),
                feed_url: format!("http://{addr}/feed.xml"),
                feed_kind: "podcast".into(),
                enabled: true,
                poll_interval_secs: 900,
                retention_days: Some(0),
                ..Default::default()
            })
            .await
            .unwrap();

        // Case 1: 206 without Content-Range -> reject, discard partial, retry clean 200.
        let url_cr = format!("http://{addr}/missing-cr.mp3");
        let item_cr_id = "item-missing-cr".to_string();
        db.upsert_rss_feed_item_discovered(&NewRssFeedItemInput {
            id: item_cr_id.clone(),
            feed_id: feed.id.clone(),
            item_guid: "ep-missing-cr".into(),
            title: "Missing CR".into(),
            media_url: url_cr.clone(),
            mime_type: Some("audio/mpeg".into()),
            expected_bytes: Some(full_payload.len() as u64),
            published_at: Some(Utc::now()),
            status: "queued".into(),
            skip_reason: None,
        })
        .await
        .unwrap();
        let b1 = engine.process_queue_batch(1).await.unwrap();
        assert_eq!(b1["failed"], 1);
        engine.item_action(&item_cr_id, "queue").await.unwrap();
        let b2 = engine.process_queue_batch(1).await.unwrap();
        assert_eq!(b2["succeeded"], 1);
        let row_cr = db.get_rss_feed_item(&item_cr_id).await.unwrap().unwrap();
        let bytes_cr = std::fs::read(row_cr.file_path.as_deref().unwrap()).unwrap();
        assert_eq!(bytes_cr.as_slice(), full_payload);

        // Case 2: Local .part file tampered to same byte length -> digest mismatch forces fresh 200.
        let url_tp = format!("http://{addr}/tampered-part.mp3");
        let item_tp_id = "item-tampered-part".to_string();
        db.upsert_rss_feed_item_discovered(&NewRssFeedItemInput {
            id: item_tp_id.clone(),
            feed_id: feed.id.clone(),
            item_guid: "ep-tampered".into(),
            title: "Tampered Part".into(),
            media_url: url_tp,
            mime_type: Some("audio/mpeg".into()),
            expected_bytes: Some(full_payload.len() as u64),
            published_at: Some(Utc::now()),
            status: "queued".into(),
            skip_reason: None,
        })
        .await
        .unwrap();
        let b3 = engine.process_queue_batch(1).await.unwrap();
        assert_eq!(b3["failed"], 1);
        let part_path = tmp
            .path()
            .join(".staging")
            .join(format!("rss-{}.part", sanitize_path_segment(&item_tp_id)));
        std::fs::write(&part_path, b"XXXXXXXXXX").unwrap();
        engine.item_action(&item_tp_id, "queue").await.unwrap();
        let b4 = engine.process_queue_batch(1).await.unwrap();
        assert_eq!(b4["succeeded"], 1);
        let row_tp = db.get_rss_feed_item(&item_tp_id).await.unwrap().unwrap();
        let bytes_tp = std::fs::read(row_tp.file_path.as_deref().unwrap()).unwrap();
        assert_eq!(bytes_tp.as_slice(), full_payload);

        server.abort();
    }

    #[tokio::test]
    async fn rss_enclosure_quarantines_catalog_target_to_channel_feed_only() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let cfg = FeedsDomainConfig {
            root_path: tmp.path().to_path_buf(),
            retention_days: 0,
            ..Default::default()
        };
        let engine = RssFeedEngine::new(cfg, db.clone(), EventBus::default());
        let now = Utc::now();
        let tv_item = CatalogItem {
            id: "tv-quarantine-target".into(),
            kind: MediaKind::Tv,
            title: "Main TV Show".into(),
            year: Some(2025),
            external_id: None,
            monitored: true,
            quality_profile: "hd".into(),
            root_path: tmp.path().join("tv"),
            status: "continuing".into(),
            metadata_json: json!({}),
            created_at: now,
            updated_at: now,
        };
        db.upsert_catalog_item(&tv_item).await.unwrap();

        let feed = db
            .upsert_rss_feed(&NewRssFeedInput {
                id: "feed-quarantine-1".into(),
                title: "Quarantined Feed".into(),
                feed_url: "https://feeds.example.com/quarantine.xml".into(),
                feed_kind: "podcast".into(),
                enabled: true,
                poll_interval_secs: 900,
                retention_days: Some(0),
                ..Default::default()
            })
            .await
            .unwrap();
        db.set_rss_feed_catalog_item(&feed.id, &tv_item.id)
            .await
            .unwrap();
        let linked = db.get_rss_feed(&feed.id).await.unwrap().unwrap();
        let err = engine
            .ensure_catalog_item_for_feed(tmp.path(), Some(&linked), &linked.title, &linked.id)
            .await
            .unwrap_err();
        assert!(
            matches!(err, MonarrError::Policy(_)),
            "expected Policy error blocking non-ChannelFeed promotion, got {err:?}"
        );
    }

    #[tokio::test]
    async fn w09_rss_enclosure_crash_job_rollback_reopen_tamper_lease_and_delivery_hold() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let enclosure_hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&enclosure_hits);
        let payload = b"w09-rss-verified-audio-bytes-v1";
        let server_task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let hits = Arc::clone(&hits_clone);
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    if first_line.starts_with("GET /feed.xml") {
                        let base = format!("http://127.0.0.1:{}", addr.port());
                        let body = format!(
                            r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd"><channel>
  <title>W09 Cast</title>
  <link>{base}</link>
  <itunes:image href="{base}/art.jpg" />
  <item>
    <guid>ep-w09-1</guid>
    <title>W09 Episode</title>
    <pubDate>Wed, 15 Apr 2026 12:00:00 +0000</pubDate>
    <enclosure url="{base}/ep-w09.mp3" length="{len}" type="audio/mpeg" />
  </item>
</channel></rss>"#,
                            len = payload.len()
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/rss+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first_line.starts_with("GET /ep-w09.mp3") {
                        hits.fetch_add(1, Ordering::SeqCst);
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            payload.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(payload).await;
                    }
                });
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("w09-rss-e2e.db");
        let root = tmp.path().join("rss-lib");
        std::fs::create_dir_all(&root).unwrap();
        let cfg = FeedsDomainConfig {
            root_path: root.clone(),
            retention_days: 0,
            ..Default::default()
        };

        let (item_id, receipt_key) = {
            let db1 = Database::open(&db_path).unwrap();
            let bus1 = EventBus::default();
            let engine1 = RssFeedEngine::new(cfg.clone(), db1.clone(), bus1.clone())
                .with_test_allow_loopback(true);
            let added = engine1
                .add_feed(AddRssFeedReq {
                    feed_url: format!("http://127.0.0.1:{}/feed.xml", addr.port()),
                    ..Default::default()
                })
                .await
                .unwrap();
            let feed_id = added["feed"]["id"].as_str().unwrap().to_string();
            let (items, _) = db1
                .list_rss_feed_items(Some(&feed_id), None, 10, 0)
                .await
                .unwrap();
            let item_id = items[0].id.clone();

            // Inject job-insert failure inside single-tx commit after file placement.
            db1.with_conn(|conn| {
                conn.execute_batch(
                    "CREATE TEMP TRIGGER fail_rss_pp_jobs BEFORE INSERT ON postprocess_jobs
                     BEGIN SELECT RAISE(ABORT, 'injected_rss_job_insert_fail'); END;",
                )
                .map_err(|e| MonarrError::Database(e.to_string()))
            })
            .await
            .unwrap();

            let batch = engine1.process_queue_batch(1).await.unwrap();
            assert_eq!(batch["failed"], 1);
            assert_eq!(enclosure_hits.load(Ordering::SeqCst), 1);

            // Zero completion announcements and zero partial DB rows on rollback!
            assert!(
                bus1.recent(20).is_empty(),
                "failed job insert must emit 0 completion/import events"
            );
            assert!(db1.list_media_files(None).await.unwrap().is_empty());
            assert!(db1.list_postprocess_jobs_v2(None).await.unwrap().is_empty());
            assert_eq!(
                db1.with_conn(|conn| {
                    conn.query_row("SELECT COUNT(*) FROM import_effects", [], |r| {
                        r.get::<_, i64>(0)
                    })
                    .map_err(|e| MonarrError::Database(e.to_string()))
                })
                .await
                .unwrap(),
                0
            );
            assert_eq!(
                db1.get_rss_feed_item(&item_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .status,
                "failed"
            );

            // Pending durable receipt survives with placed file on disk; simulate
            // recovery eligibility after restart (`reset_stale_downloading` / retry).
            let pending = db1
                .pending_publication_receipts(RSS_PUBLICATION_KEY_PREFIX)
                .await
                .unwrap();
            assert_eq!(pending.len(), 1);
            let (rkey, rval) = &pending[0];
            let dest_path = PathBuf::from(rval["destination"].as_str().unwrap());
            assert_eq!(std::fs::read(&dest_path).unwrap(), payload);
            db1.with_conn({
                let iid = item_id.clone();
                move |conn| {
                    conn.execute(
                        "UPDATE rss_feed_items SET status = 'queued' WHERE id = ?1",
                        params![iid],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                    Ok(())
                }
            })
            .await
            .unwrap();
            (item_id, rkey.clone())
        };

        // Reopen #1: verify expired lease fails closed,
        // then recover intact file cleanly with 0 redownloads.
        let mf_id = {
            let db2 = Database::open(&db_path).unwrap();
            let bus2 = EventBus::default();
            let mut rx2 = bus2.subscribe();

            // Control B: Expired worker lease -> must fail closed!
            db2.with_conn(|conn| {
                conn.execute(
                    "INSERT INTO transfer_recovery(kind, id, info_hash, attempt_id, revision, due_ms, lease_until_ms, created_at)
                     VALUES('receipt', 'rss-lease-bind', '0123456789abcdef0123456789abcdef01234567', 'att-rss', 1, 0, 1, '2026-01-01T00:00:00Z')",
                    [],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .unwrap();
            let expired_work = db2
                .transfer_work(true)
                .await
                .unwrap()
                .into_iter()
                .find(|w| w.id == "rss-lease-bind")
                .unwrap();
            let claimed = db2
                .claim_transfer_work(expired_work)
                .await
                .unwrap()
                .unwrap();
            db2.with_conn(|conn| {
                conn.execute(
                    "UPDATE transfer_recovery SET lease_until_ms = 1 WHERE id = 'rss-lease-bind'",
                    [],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(())
            })
            .await
            .unwrap();
            let engine_expired =
                RssFeedEngine::new(cfg.clone(), db2.for_recovery(&claimed), bus2.clone())
                    .with_test_allow_loopback(true);
            assert!(engine_expired
                .reconcile_pending_publications()
                .await
                .is_err());
            assert!(bus2.recent(10).is_empty());
            assert!(rx2.try_recv().is_err());
            assert!(db2.list_media_files(None).await.unwrap().is_empty());

            // Recover valid placed file without re-downloading over HTTP!
            let engine2 = RssFeedEngine::new(cfg.clone(), db2.clone(), bus2.clone())
                .with_test_allow_loopback(true);
            assert_eq!(engine2.reconcile_pending_publications().await.unwrap(), 1);
            assert_eq!(enclosure_hits.load(Ordering::SeqCst), 1);
            assert!(db2.get_kv(&receipt_key).await.unwrap().is_none());

            let item_done = db2.get_rss_feed_item(&item_id).await.unwrap().unwrap();
            assert_eq!(item_done.status, "downloaded");
            let mf_id = item_done.media_file_id.clone().unwrap();
            assert_eq!(db2.list_media_files(None).await.unwrap().len(), 1);

            let jobs = db2.list_postprocess_jobs_v2(None).await.unwrap();
            assert_eq!(jobs.len(), 2);
            assert!(jobs
                .iter()
                .any(|j| j.job_kind == PostProcessJobKind::FeedMediainfoProbe.as_str()));
            assert!(jobs
                .iter()
                .any(|j| j.job_kind == PostProcessJobKind::FeedArtworkFetch.as_str()));

            // Re-enqueuing identical jobs deduplicates cleanly (1 per revision).
            db2.with_conn({
                let jobs_clone = jobs.clone();
                move |conn| {
                    assert_eq!(Database::enqueue_postprocess_jobs_tx(conn, &jobs_clone)?, 0);
                    Ok(())
                }
            })
            .await
            .unwrap();
            assert_eq!(db2.list_postprocess_jobs_v2(None).await.unwrap().len(), 2);

            let mut completed_count = 0usize;
            let mut imported_count = 0usize;
            while let Ok(ev) = rx2.try_recv() {
                match ev {
                    MonarrEvent::FeedDownloadProgress { stage, .. } if stage == "completed" => {
                        completed_count += 1;
                    }
                    MonarrEvent::FileImported { .. } => {
                        imported_count += 1;
                    }
                    _ => {}
                }
            }
            assert_eq!(completed_count, 1);
            assert_eq!(imported_count, 1);
            let recent = bus2.recent(20);
            assert_eq!(
                recent
                    .iter()
                    .filter(|e| matches!(e, MonarrEvent::FileImported { .. }))
                    .count(),
                1
            );
            mf_id
        };
        let _ = &mf_id;

        // Commit + lost notification ack via local 127.0.0.1 sinks + Reopen #2.
        #[cfg(feature = "notifiarr")]
        {
            let (sink_addr, sink_captured, _) =
                crate::ops::notifiarr::tests::spawn_mock_receiver().await;
            let mut ncfg = crate::ops::notifiarr::tests::import_channels(sink_addr);
            ncfg.channels[0].name = "ok-sink".into();
            ncfg.channels[0].target = format!("http://{sink_addr}/first");
            ncfg.channels[1].name = "lost-sink".into();
            ncfg.channels[1].target = format!("http://{sink_addr}/lost-import");

            {
                let db_n = Database::open(&db_path).unwrap();
                let notif = crate::ops::notifiarr::NotificationsEngine::new(
                    ncfg.clone(),
                    db_n.clone(),
                    EventBus::default(),
                );
                let cancel = CancellationToken::new();
                let worker = {
                    let cancel = cancel.clone();
                    let notif = notif.clone();
                    tokio::spawn(async move { notif.run(cancel).await })
                };
                tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        if !db_n.reconcilable_import_effects().await.unwrap().is_empty() {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
                cancel.cancel();
                worker.await.unwrap().unwrap();
            }

            // Reopen #2: 0 redownloads, 0 repeat deliveries to confirmed recipient,
            // and visible held state for uncertain recipient.
            let db3 = Database::open(&db_path).unwrap();
            let engine3 = RssFeedEngine::new(cfg.clone(), db3.clone(), EventBus::default())
                .with_test_allow_loopback(true);
            assert_eq!(engine3.reconcile_pending_publications().await.unwrap(), 0);
            assert_eq!(enclosure_hits.load(Ordering::SeqCst), 1);

            let held = db3.reconcilable_import_effects().await.unwrap();
            assert_eq!(held.len(), 1);
            assert_eq!(held[0].0, mf_id);
            assert_eq!(held[0].1, "check_delivery_history");
            assert_eq!(held[0].2.len(), 1);
            let rstates = db3.import_recipient_states(&mf_id).await.unwrap();
            assert_eq!(rstates.iter().filter(|(_, s)| s == "sent").count(), 1);
            assert_eq!(rstates.iter().filter(|(_, s)| s == "uncertain").count(), 1);

            let notif3 = crate::ops::notifiarr::NotificationsEngine::new(
                ncfg,
                db3.clone(),
                EventBus::default(),
            );
            assert_eq!(notif3.reconcile_held_import_effects().await.unwrap(), 0);
            let caps = sink_captured.lock().await;
            assert_eq!(
                caps.iter().filter(|(p, _, _)| p == "first").count(),
                1,
                "confirmed recipient must not receive repeated deliveries"
            );
            assert_eq!(
                caps.iter().filter(|(p, _, _)| p == "lost-import").count(),
                1
            );
        }

        // Control A: Changed destination bytes in an isolated pending receipt -> must fail closed!
        {
            let tamper_tmp = tempfile::tempdir().unwrap();
            let tamper_db_path = tamper_tmp.path().join("tamper.db");
            let tamper_root = tamper_tmp.path().join("rss-lib");
            std::fs::create_dir_all(&tamper_root).unwrap();
            let tamper_cfg = FeedsDomainConfig {
                root_path: tamper_root,
                ..cfg
            };
            let tamper_dest = {
                let db_t1 = Database::open(&tamper_db_path).unwrap();
                let eng_t1 =
                    RssFeedEngine::new(tamper_cfg.clone(), db_t1.clone(), EventBus::default())
                        .with_test_allow_loopback(true);
                let added = eng_t1
                    .add_feed(AddRssFeedReq {
                        feed_url: format!("http://127.0.0.1:{}/feed.xml", addr.port()),
                        ..Default::default()
                    })
                    .await
                    .unwrap();
                let feed_id_t = added["feed"]["id"].as_str().unwrap().to_string();
                let (items_t, _) = db_t1
                    .list_rss_feed_items(Some(&feed_id_t), None, 10, 0)
                    .await
                    .unwrap();
                let item_id_t = items_t[0].id.clone();
                db_t1
                    .with_conn(|conn| {
                        conn.execute_batch(
                            "CREATE TEMP TRIGGER fail_rss_tamper_jobs BEFORE INSERT ON postprocess_jobs
                             BEGIN SELECT RAISE(ABORT, 'injected_rss_tamper_job_fail'); END;",
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))
                    })
                    .await
                    .unwrap();
                let batch_t = eng_t1.process_queue_batch(1).await.unwrap();
                assert_eq!(batch_t["failed"], 1);
                let pending_t = db_t1
                    .pending_publication_receipts(RSS_PUBLICATION_KEY_PREFIX)
                    .await
                    .unwrap();
                assert_eq!(pending_t.len(), 1);
                let dest_t = PathBuf::from(pending_t[0].1["destination"].as_str().unwrap());
                db_t1
                    .with_conn(move |conn| {
                        conn.execute(
                            "UPDATE rss_feed_items SET status = 'queued' WHERE id = ?1",
                            params![item_id_t],
                        )
                        .map_err(|e| MonarrError::Database(e.to_string()))?;
                        Ok(())
                    })
                    .await
                    .unwrap();
                dest_t
            };
            let hits_before_tamper = enclosure_hits.load(Ordering::SeqCst);
            std::fs::write(&tamper_dest, b"tampered-rss-destination-bytes!").unwrap();
            let db_t2 = Database::open(&tamper_db_path).unwrap();
            let bus_t2 = EventBus::default();
            let eng_tamper = RssFeedEngine::new(tamper_cfg, db_t2.clone(), bus_t2.clone())
                .with_test_allow_loopback(true);
            assert!(eng_tamper.reconcile_pending_publications().await.is_err());
            assert!(bus_t2.recent(10).is_empty());
            assert!(db_t2.list_media_files(None).await.unwrap().is_empty());
            assert_eq!(enclosure_hits.load(Ordering::SeqCst), hits_before_tamper);
        }

        server_task.abort();
    }

    #[tokio::test]
    async fn w09_publication_same_path_tamper_hold_and_authorized_replacement_across_reopen() {
        use axum::body::Body;
        use axum::extract::ConnectInfo;
        use axum::http::{Request, StatusCode};
        use monarr_core::config::MediaServerConfig;
        use monarr_core::{CatalogItem, ImportMode, MediaKind};
        use monarr_mediaserver::MediaServerEngine;
        use monarr_storage::{PreparedFile, PublicationMode, PublicationReceipt, StorageEngine};
        use std::io::{Read as _, Write as _};
        use std::net::SocketAddr;
        use tower::ServiceExt as _;

        let with_loopback = |mut req: Request<Body>| -> Request<Body> {
            req.extensions_mut()
                .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5050))));
            req
        };

        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("w09-same-path.db");
        let staging_root = tmp.path().join("staging");
        let media_root = tmp.path().join("media");
        std::fs::create_dir_all(&staging_root).unwrap();
        std::fs::create_dir_all(&media_root).unwrap();

        let show_dir = media_root.join("W09 Same Path Show");
        let dest_path = show_dir.join("ep01.mp3");
        let neighbor_dest = show_dir.join("ep02-clean.mp3");
        let item_id = "cat-rss-same-path-1";
        let neighbor_item_id = "cat-rss-same-path-neighbor";
        let auth_token = "w09-same-path-token";

        let v1_bytes = b"w09-verified-v1-audio-payload-32";
        let tampered_bytes = b"w09-TAMPERED-v1-audio-payload-32";
        let v2_bytes = b"w09-authorized-v2-replacement!!";
        let clean_bytes = b"w09-clean-neighbor-payload-32!!!";
        assert_eq!(v1_bytes.len(), tampered_bytes.len());

        let now = Utc::now();
        let item = CatalogItem {
            id: item_id.into(),
            kind: MediaKind::ChannelFeed,
            title: "W09 Same Path Show".into(),
            year: Some(2026),
            external_id: None,
            monitored: true,
            quality_profile: "feeds-audio".into(),
            root_path: show_dir.clone(),
            status: "available".into(),
            metadata_json: json!({ "source": "rss" }),
            created_at: now,
            updated_at: now,
        };
        let neighbor_item = CatalogItem {
            id: neighbor_item_id.into(),
            kind: MediaKind::ChannelFeed,
            title: "W09 Clean Neighbor Show".into(),
            year: Some(2026),
            external_id: None,
            monitored: true,
            quality_profile: "feeds-audio".into(),
            root_path: show_dir.clone(),
            status: "available".into(),
            metadata_json: json!({ "source": "rss" }),
            created_at: now,
            updated_at: now,
        };

        let db1 = Database::open(&db_path).unwrap();
        let sroots = std::slice::from_ref(&staging_root);
        let mroots = std::slice::from_ref(&media_root);

        // Publish v1 and a clean sibling through PublicationReceipt + register_verified_media.
        let src_v1 = staging_root.join("v1.mp3");
        std::fs::write(&src_v1, v1_bytes).unwrap();
        let id_v1 = StorageEngine::inspect_file(&src_v1).unwrap();
        let prep_v1 = PreparedFile::prepare(
            &src_v1,
            &dest_path,
            &id_v1,
            ImportMode::Copy,
            sroots,
            mroots,
        )
        .unwrap();
        let mut receipt_v1: PublicationReceipt = prep_v1.to_receipt(
            PublicationMode::Copy,
            Some(item_id.into()),
            Some("rev-v1".into()),
            None,
        );
        let key_v1 = "publication.test.v1.ep01";
        db1.reserve_publication_effect(key_v1, &serde_json::to_value(&receipt_v1).unwrap(), None)
            .await
            .unwrap();
        prep_v1.publish_checked(sroots, mroots, || Ok(())).unwrap();
        prep_v1.verify_bytes().unwrap();
        let inst_v1 = prep_v1.installed().unwrap();
        let mf_v1 = MediaFileEntry {
            id: "mf-w09-same-v1".into(),
            catalog_item_id: item_id.into(),
            path: dest_path.clone(),
            size_bytes: inst_v1.size_bytes,
            dev: inst_v1.dev,
            ino: inst_v1.ino,
            quality_label: "audio".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        };
        db1.register_verified_media(std::slice::from_ref(&item), vec![mf_v1.clone()])
            .await
            .unwrap();
        receipt_v1.mark_committed();
        prep_v1.retire_original(sroots, mroots).unwrap();
        db1.with_conn(move |conn| {
            conn.execute("DELETE FROM kv_settings WHERE key = ?1", params![key_v1])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let src_clean = staging_root.join("clean.mp3");
        std::fs::write(&src_clean, clean_bytes).unwrap();
        let id_clean = StorageEngine::inspect_file(&src_clean).unwrap();
        let prep_clean = PreparedFile::prepare(
            &src_clean,
            &neighbor_dest,
            &id_clean,
            ImportMode::Copy,
            sroots,
            mroots,
        )
        .unwrap();
        let key_clean = "publication.test.v1.ep02-clean";
        let mut receipt_clean = prep_clean.to_receipt(
            PublicationMode::Copy,
            Some(neighbor_item_id.into()),
            Some("rev-clean".into()),
            None,
        );
        db1.reserve_publication_effect(
            key_clean,
            &serde_json::to_value(&receipt_clean).unwrap(),
            None,
        )
        .await
        .unwrap();
        prep_clean
            .publish_checked(sroots, mroots, || Ok(()))
            .unwrap();
        let inst_clean = prep_clean.installed().unwrap();
        let mf_clean = MediaFileEntry {
            id: "mf-w09-clean".into(),
            catalog_item_id: neighbor_item_id.into(),
            path: neighbor_dest.clone(),
            size_bytes: inst_clean.size_bytes,
            dev: inst_clean.dev,
            ino: inst_clean.ino,
            quality_label: "audio".into(),
            score: 100,
            source_info_hash: None,
            imported_at: now,
        };
        db1.register_verified_media(&[neighbor_item], vec![mf_clean.clone()])
            .await
            .unwrap();
        receipt_clean.mark_committed();
        prep_clean.retire_original(sroots, mroots).unwrap();
        db1.with_conn(move |conn| {
            conn.execute("DELETE FROM kv_settings WHERE key = ?1", params![key_clean])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        // Pre-edit readback: open_verified_media_file, verified_media_file, and MediaServerEngine
        // playback all serve the matching unchanged v1 bytes.
        {
            let (entry, mut handle) = db1
                .open_verified_media_file(&mf_v1.id)
                .await
                .unwrap()
                .expect("published v1 must verify before tampering");
            assert_eq!(entry.path, dest_path);
            let mut got = Vec::new();
            handle.read_to_end(&mut got).unwrap();
            assert_eq!(got.as_slice(), v1_bytes);
            assert!(db1.verified_media_file(&mf_v1.id).await.unwrap().is_some());

            let srv = MediaServerEngine::new(MediaServerConfig::default(), db1.clone())
                .with_auth_token(auth_token)
                .with_allowed_media_roots(vec![media_root.clone()]);
            let resp = srv
                .router()
                .oneshot(with_loopback(
                    Request::builder()
                        .uri(format!("/stream/{}", mf_v1.id))
                        .header("x-emby-token", auth_token)
                        .body(Body::empty())
                        .unwrap(),
                ))
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let body = axum::body::to_bytes(resp.into_body(), 1024).await.unwrap();
            assert_eq!(&body[..], v1_bytes);
        }

        // Unauthorized same-size, mtime-restored, in-place rewrite on dest_path.
        let orig_mtime = std::fs::metadata(&dest_path).unwrap().modified().unwrap();
        {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .truncate(false)
                .open(&dest_path)
                .unwrap();
            f.write_all(tampered_bytes).unwrap();
            f.sync_all().unwrap();
            f.set_modified(orig_mtime).unwrap();
        }
        let post_meta = std::fs::metadata(&dest_path).unwrap();
        assert_eq!(post_meta.len(), v1_bytes.len() as u64);
        assert_eq!(post_meta.modified().unwrap(), orig_mtime);

        // Verified lookup and feed playback must deny access and persist IDENTITY_HOLD,
        // while keeping the clean neighbor file readable.
        assert!(db1.verified_media_file(&mf_v1.id).await.unwrap().is_none());
        assert!(db1
            .open_verified_media_file(&mf_v1.id)
            .await
            .unwrap()
            .is_none());
        {
            let srv = MediaServerEngine::new(MediaServerConfig::default(), db1.clone())
                .with_auth_token(auth_token)
                .with_allowed_media_roots(vec![media_root.clone()]);
            let denied = srv
                .router()
                .oneshot(with_loopback(
                    Request::builder()
                        .uri(format!("/stream/{}", mf_v1.id))
                        .header("x-emby-token", auth_token)
                        .body(Body::empty())
                        .unwrap(),
                ))
                .await
                .unwrap();
            assert_eq!(denied.status(), StatusCode::NOT_FOUND);
        }
        assert!(db1.catalog_item_has_identity_hold(item_id).await.unwrap());
        assert!(db1
            .verified_media_file(&mf_clean.id)
            .await
            .unwrap()
            .is_some());
        drop(db1);

        // Reopen #1: denial and IDENTITY_HOLD persist across SQLite reopen.
        let db2 = Database::open(&db_path).unwrap();
        assert!(db2.verified_media_file(&mf_v1.id).await.unwrap().is_none());
        assert!(db2
            .open_verified_media_file(&mf_v1.id)
            .await
            .unwrap()
            .is_none());
        assert!(db2.catalog_item_has_identity_hold(item_id).await.unwrap());
        {
            let srv2 = MediaServerEngine::new(MediaServerConfig::default(), db2.clone())
                .with_auth_token(auth_token)
                .with_allowed_media_roots(vec![media_root.clone()]);
            let denied2 = srv2
                .router()
                .oneshot(with_loopback(
                    Request::builder()
                        .uri(format!("/stream/{}", mf_v1.id))
                        .header("x-emby-token", auth_token)
                        .body(Body::empty())
                        .unwrap(),
                ))
                .await
                .unwrap();
            assert_eq!(denied2.status(), StatusCode::NOT_FOUND);
        }

        // Unreconciled replacement attempt at the held path must fail closed without clobbering.
        let src_v2 = staging_root.join("v2.mp3");
        std::fs::write(&src_v2, v2_bytes).unwrap();
        let id_v2 = StorageEngine::inspect_file(&src_v2).unwrap();
        assert!(PreparedFile::prepare(
            &src_v2,
            &dest_path,
            &id_v2,
            ImportMode::Move,
            sroots,
            mroots,
        )
        .is_err());
        assert_eq!(std::fs::read(&dest_path).unwrap(), tampered_bytes);

        let held_conflict_entry = MediaFileEntry {
            id: "mf-w09-same-v2".into(),
            catalog_item_id: item_id.into(),
            path: dest_path.clone(),
            size_bytes: id_v2.size_bytes,
            dev: id_v2.dev,
            ino: id_v2.ino,
            quality_label: "audio".into(),
            score: 100,
            source_info_hash: None,
            imported_at: Utc::now(),
        };
        assert!(db2
            .register_verified_media(std::slice::from_ref(&item), vec![held_conflict_entry])
            .await
            .is_err());
        assert!(db2.catalog_item_has_identity_hold(item_id).await.unwrap());

        // Authorized reconciliation of tampered artifact + held DB row, followed by
        // authorized PublicationReceipt verified replacement at the exact same dest_path.
        let quarantine_path = show_dir.join(".quarantine-ep01.mp3");
        std::fs::rename(&dest_path, &quarantine_path).unwrap();
        db2.with_conn({
            let old_id = mf_v1.id.clone();
            move |conn| {
                let deleted = conn
                    .execute(
                        "DELETE FROM media_files WHERE id = ?1 AND superseded = 2",
                        params![old_id],
                    )
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                assert_eq!(deleted, 1);
                Ok(())
            }
        })
        .await
        .unwrap();

        let prep_v2 = PreparedFile::prepare(
            &src_v2,
            &dest_path,
            &id_v2,
            ImportMode::Move,
            sroots,
            mroots,
        )
        .unwrap();
        let mut receipt_v2: PublicationReceipt = prep_v2.to_receipt(
            PublicationMode::Move,
            Some(item_id.into()),
            Some("rev-v2".into()),
            None,
        );
        let key_v2 = "publication.test.v2.ep01";
        db2.reserve_publication_effect(key_v2, &serde_json::to_value(&receipt_v2).unwrap(), None)
            .await
            .unwrap();
        prep_v2.publish_checked(sroots, mroots, || Ok(())).unwrap();
        prep_v2.verify_bytes().unwrap();
        let inst_v2 = prep_v2.installed().unwrap();
        let mf_v2 = MediaFileEntry {
            id: "mf-w09-same-v2".into(),
            catalog_item_id: item_id.into(),
            path: dest_path.clone(),
            size_bytes: inst_v2.size_bytes,
            dev: inst_v2.dev,
            ino: inst_v2.ino,
            quality_label: "audio".into(),
            score: 200,
            source_info_hash: None,
            imported_at: Utc::now(),
        };
        db2.register_verified_media(&[item], vec![mf_v2.clone()])
            .await
            .unwrap();
        receipt_v2.mark_committed();
        prep_v2.retire_original(sroots, mroots).unwrap();
        db2.with_conn(move |conn| {
            conn.execute("DELETE FROM kv_settings WHERE key = ?1", params![key_v2])
                .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        assert!(!db2.catalog_item_has_identity_hold(item_id).await.unwrap());
        assert!(!src_v2.exists());
        assert!(db2
            .pending_publication_receipts("publication.test.")
            .await
            .unwrap()
            .is_empty());
        drop(db2);

        // Reopen #2: authorized replacement and feed playback read the new v2 bytes cleanly.
        let db3 = Database::open(&db_path).unwrap();
        assert!(!db3.catalog_item_has_identity_hold(item_id).await.unwrap());
        let (verified_v2, mut handle_v2) = db3
            .open_verified_media_file(&mf_v2.id)
            .await
            .unwrap()
            .expect("authorized v2 replacement must verify across reopen");
        assert_eq!(verified_v2.path, dest_path);
        let mut readback = Vec::new();
        handle_v2.read_to_end(&mut readback).unwrap();
        assert_eq!(readback.as_slice(), v2_bytes);
        assert!(db3.verified_media_file(&mf_v2.id).await.unwrap().is_some());

        let srv3 = MediaServerEngine::new(MediaServerConfig::default(), db3.clone())
            .with_auth_token(auth_token)
            .with_allowed_media_roots(vec![media_root]);
        let app3 = srv3.router();
        let ok_v2 = app3
            .clone()
            .oneshot(with_loopback(
                Request::builder()
                    .uri(format!("/stream/{}", mf_v2.id))
                    .header("x-emby-token", auth_token)
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(ok_v2.status(), StatusCode::OK);
        let body_v2 = axum::body::to_bytes(ok_v2.into_body(), 1024).await.unwrap();
        assert_eq!(&body_v2[..], v2_bytes);

        let ok_clean = app3
            .oneshot(with_loopback(
                Request::builder()
                    .uri(format!("/stream/{}", mf_clean.id))
                    .header("x-emby-token", auth_token)
                    .body(Body::empty())
                    .unwrap(),
            ))
            .await
            .unwrap();
        assert_eq!(ok_clean.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn rss_run_loop_retention_timer_is_strictly_preview_only_while_explicit_apply_prunes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("rss-timer");
        std::fs::create_dir_all(root.join("Show")).unwrap();
        let db = Database::open(&tmp.path().join("rss-timer.db")).unwrap();

        let feed = db
            .upsert_rss_feed(&NewRssFeedInput {
                id: "feed-timer".into(),
                title: "Timer Show".into(),
                feed_url: "https://feeds.example.org/timer.xml".into(),
                feed_kind: "podcast".into(),
                enabled: false,
                retention_days: Some(1),
                ..Default::default()
            })
            .await
            .unwrap();

        let file_path = root.join("Show/old.mp3");
        let payload = b"old-podcast-bytes";
        std::fs::write(&file_path, payload).unwrap();
        db.upsert_rss_feed_item_discovered(&NewRssFeedItemInput {
            id: "item-timer-old".into(),
            feed_id: feed.id.clone(),
            item_guid: "guid-timer-old".into(),
            title: "Old Ep".into(),
            media_url: "https://cdn.example.org/old.mp3".into(),
            status: "discovered".into(),
            ..Default::default()
        })
        .await
        .unwrap();
        let item = db
            .get_rss_feed_item("item-timer-old")
            .await
            .unwrap()
            .unwrap();
        let path_str = file_path.to_string_lossy().to_string();
        let root_str = root.to_string_lossy().to_string();
        let ident = StorageEngine::inspect_file(&file_path).unwrap();
        let digest = Sha256::digest(payload).to_vec();
        let old_ts = (Utc::now() - ChronoDuration::days(10)).to_rfc3339();
        let item_id_sql = item.id.clone();
        let feed_id_sql = feed.id.clone();
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO catalog_items(id, kind, title, root_path, created_at, updated_at)
                 VALUES ('cat-rss-timer', 'channel_feed', 'Timer Show', ?1, ?2, ?2)",
                params![root_str, old_ts],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "UPDATE rss_feeds SET catalog_item_id = 'cat-rss-timer' WHERE id = ?1",
                params![feed_id_sql],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO media_files(id, catalog_item_id, path, size_bytes, dev, ino, imported_at)
                 VALUES ('mf-rss-timer', 'cat-rss-timer', ?1, ?2, ?3, ?4, ?5)",
                params![
                    path_str,
                    payload.len() as i64,
                    ident.dev as i64,
                    ident.ino as i64,
                    old_ts
                ],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "INSERT INTO media_file_revisions(media_file_id, sha256, stat_token)
                 VALUES ('mf-rss-timer', ?1, '')",
                params![digest],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            conn.execute(
                "UPDATE rss_feed_items
                 SET status = 'downloaded', media_file_id = 'mf-rss-timer',
                     file_path = ?2, file_size_bytes = ?3, downloaded_at = ?4
                 WHERE id = ?1",
                params![item_id_sql, path_str, payload.len() as i64, old_ts],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let engine = RssFeedEngine::new(
            FeedsDomainConfig {
                root_path: root.clone(),
                ..Default::default()
            },
            db.clone(),
            EventBus::default(),
        );
        assert_eq!(engine.preview_retention().await.unwrap().len(), 1);

        let cancel = CancellationToken::new();
        let run_cancel = cancel.clone();
        let run_engine = engine.clone();
        let handle = tokio::spawn(async move {
            run_engine
                .run_loop_with_retention_interval(run_cancel, Duration::from_millis(20))
                .await
        });
        tokio::time::sleep(Duration::from_millis(90)).await;
        cancel.cancel();
        handle.await.unwrap().unwrap();

        // Scheduled timer MUST remain strictly preview-only: bytes, row, and no recycle staging.
        assert!(file_path.exists());
        assert!(!root.join(".monarr-recycle").exists());
        assert_eq!(
            db.get_rss_feed_item("item-timer-old")
                .await
                .unwrap()
                .unwrap()
                .status,
            "downloaded"
        );

        // Explicit apply_retention still sees the candidate and safely stages it.
        assert_eq!(engine.apply_retention().await.unwrap(), 1);
        assert!(!file_path.exists());
        assert_eq!(
            db.get_rss_feed_item("item-timer-old")
                .await
                .unwrap()
                .unwrap()
                .status,
            "deleted"
        );
    }

    #[tokio::test]
    async fn rss_double_import_opml_and_export_round_trip_preserve_state_and_idempotency() {
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::open(&tmp.path().join("opml-double.db")).unwrap();
        let engine = RssFeedEngine::new(
            FeedsDomainConfig {
                root_path: tmp.path().to_path_buf(),
                ..Default::default()
            },
            db.clone(),
            EventBus::default(),
        );
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<opml version="2.0">
  <body>
    <outline text="Show &amp; Notes" title="Show &amp; Notes" type="rss" xmlUrl="https://cdn.example.org/show.xml" />
    <outline text="Duplicate Show" type="rss" xmlUrl="https://cdn.example.org/show.xml" />
  </body>
</opml>"#;
        let first = engine.import_opml(xml, false, true).await.unwrap();
        assert_eq!(first["imported_count"], 1);
        assert_eq!(first["skipped_count"], 0);
        let feed_id = first["feed_ids"][0].as_str().unwrap().to_string();

        // Customize feed settings; second import_opml must not clobber them.
        engine
            .update_feed(
                &feed_id,
                RssFeedPatch {
                    title: Some("Customized Title".into()),
                    enabled: Some(false),
                    retention_days: Some(Some(14)),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let xml_second = r#"<?xml version="1.0" encoding="utf-8"?>
<opml version="2.0">
  <body>
    <outline text="Show &amp; Notes" title="Show &amp; Notes" type="rss" xmlUrl="https://cdn.example.org/show.xml" />
    <outline text="Second Feed" title="Second Feed" type="rss" xmlUrl="https://cdn.example.org/second.xml" />
  </body>
</opml>"#;
        let second = engine.import_opml(xml_second, false, true).await.unwrap();
        assert_eq!(second["imported_count"], 1);
        assert_eq!(second["skipped_count"], 1);
        let preserved = db.get_rss_feed(&feed_id).await.unwrap().unwrap();
        assert_eq!(preserved.title, "Customized Title");
        assert!(!preserved.enabled);
        assert_eq!(preserved.retention_days, Some(14));

        // Export -> portable re-import -> export remains deterministic and idempotent.
        let exported = engine.export_opml().await.unwrap();
        let exported_xml = exported["xml"].as_str().unwrap();
        assert_eq!(exported["count"], 2);
        let reimport = engine
            .portable_opml_import(exported_xml, true)
            .await
            .unwrap();
        assert_eq!(reimport["inserted"], 0);
        let reexported = engine.export_opml().await.unwrap();
        assert_eq!(reexported["xml"], exported["xml"]);
    }

    #[tokio::test]
    async fn rss_server_ignoring_range_with_200_ok_clears_partial_and_commits_clean_payload() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("rss-200-ignore");
        std::fs::create_dir_all(&root).unwrap();
        let body_full = b"COMPLETE-200-OK-NON-RANGED-PAYLOAD-BODY".to_vec();
        let body_srv = body_full.clone();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://127.0.0.1:{}", addr.port());
        let base_srv = base.clone();
        let srv = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let base_srv = base_srv.clone();
                let body_srv = body_srv.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    if first.starts_with("GET /feed.xml") {
                        let rss = format!(
                            r#"<?xml version="1.0"?><rss version="2.0"><channel><title>Reset Feed</title>
<item><title>Ep Reset</title><guid>ep-reset-200</guid><enclosure url="{base_srv}/ep.mp3" length="{}" type="audio/mpeg"/></item>
</channel></rss>"#,
                            body_srv.len()
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/rss+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            rss.len(),
                            rss
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first.starts_with("GET /ep.mp3") {
                        // Intentionally ignore Range and respond 200 OK with complete body.
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nETag: \"v2\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body_srv.len()
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                        let _ = sock.write_all(&body_srv).await;
                    }
                });
            }
        });

        let db_path = tmp.path().join("rss-200-ignore.db");
        let db = Database::open(&db_path).unwrap();
        let engine = RssFeedEngine::new(
            FeedsDomainConfig {
                root_path: root.clone(),
                ..Default::default()
            },
            db.clone(),
            EventBus::default(),
        )
        .with_test_allow_loopback(true);
        let added = engine
            .add_feed(AddRssFeedReq {
                feed_url: format!("{base}/feed.xml"),
                ..Default::default()
            })
            .await
            .unwrap();
        let feed_id = added["feed"]["id"].as_str().unwrap().to_string();
        let (items, _) = db
            .list_rss_feed_items(Some(&feed_id), None, 10, 0)
            .await
            .unwrap();
        let item = &items[0];

        // Seed stale partial .part state before download attempt.
        let staging = root.join(".staging");
        std::fs::create_dir_all(&staging).unwrap();
        let part_path = staging.join(format!("rss-{}.part", sanitize_path_segment(&item.id)));
        let stale_bytes = b"STALE-PARTIAL-PREFIX-";
        std::fs::write(&part_path, stale_bytes).unwrap();
        engine
            .persist_or_discard_partial(
                &item.id,
                &item.media_url,
                Some("\"v1\""),
                None,
                stale_bytes.len() as u64,
                Some(body_full.len() as u64),
                &part_path,
            )
            .await;

        let batch = engine.process_queue_batch(1).await.unwrap();
        assert_eq!(batch["succeeded"], 1);
        drop(engine);
        drop(db);

        let db2 = Database::open(&db_path).unwrap();
        let engine2 = RssFeedEngine::new(
            FeedsDomainConfig {
                root_path: root,
                ..Default::default()
            },
            db2.clone(),
            EventBus::default(),
        );
        let row = db2.get_rss_feed_item(&item.id).await.unwrap().unwrap();
        assert_eq!(row.status, "downloaded");
        assert_eq!(
            std::fs::read(row.file_path.as_ref().unwrap()).unwrap(),
            body_full
        );
        let prov = engine2.item_provenance(&item.id).await.unwrap();
        assert_eq!(prov["occurrence_key"], format!("{feed_id}:{}", item.id));
        assert_eq!(prov["media_file_id"], json!(row.media_file_id));
        assert!(prov["sha256_hex"].as_str().is_some_and(|s| s.len() == 64));
        srv.abort();
    }

    #[tokio::test]
    async fn rss_active_download_revocation_on_skip_and_delete_feed_cleans_staging_without_orphan()
    {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("rss-revoke");
        std::fs::create_dir_all(&root).unwrap();

        let started_notify = Arc::new(tokio::sync::Notify::new());
        let started_srv = Arc::clone(&started_notify);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let base = format!("http://127.0.0.1:{}", addr.port());
        let base_srv = base.clone();
        let srv = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let base_srv = base_srv.clone();
                let started_srv = Arc::clone(&started_srv);
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first = req.lines().next().unwrap_or("");
                    if first.starts_with("GET /feed.xml") {
                        let rss = format!(
                            r#"<?xml version="1.0"?><rss version="2.0"><channel><title>Slow Feed</title>
<item><title>Slow Ep</title><guid>slow-1</guid><enclosure url="{base_srv}/slow.mp3" length="4096" type="audio/mpeg"/></item>
</channel></rss>"#
                        );
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/rss+xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            rss.len(),
                            rss
                        );
                        let _ = sock.write_all(resp.as_bytes()).await;
                    } else if first.starts_with("GET /slow.mp3") {
                        let _ = sock
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nContent-Length: 4096\r\n\r\nFIRSTCHUNK")
                            .await;
                        let _ = sock.flush().await;
                        started_srv.notify_one();
                        tokio::time::sleep(Duration::from_secs(30)).await;
                    }
                });
            }
        });

        let db = Database::open(&tmp.path().join("rss-revoke.db")).unwrap();
        let engine = RssFeedEngine::new(
            FeedsDomainConfig {
                root_path: root.clone(),
                ..Default::default()
            },
            db.clone(),
            EventBus::default(),
        )
        .with_test_allow_loopback(true);

        let added = engine
            .add_feed(AddRssFeedReq {
                feed_url: format!("{base}/feed.xml"),
                ..Default::default()
            })
            .await
            .unwrap();
        let feed_id = added["feed"]["id"].as_str().unwrap().to_string();
        let (items, _) = db
            .list_rss_feed_items(Some(&feed_id), None, 10, 0)
            .await
            .unwrap();
        let item_id = items[0].id.clone();

        let worker_engine = engine.clone();
        let dl_task = tokio::spawn(async move { worker_engine.process_queue_batch(1).await });
        started_notify.notified().await;

        // While actively downloading, delete_file must refuse fail-closed.
        let del_active_err = engine
            .item_action(&item_id, "delete_file")
            .await
            .expect_err("cannot delete while download active");
        assert!(matches!(del_active_err, MonarrError::Policy(_)));

        // Skipping active download cancels stream cleanly, preserves 'skipped', and removes staging .part.
        engine.item_action(&item_id, "skip").await.unwrap();
        let batch = dl_task.await.unwrap().unwrap();
        assert_eq!(batch["succeeded"], 0);
        assert_eq!(
            db.get_rss_feed_item(&item_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            "skipped"
        );
        let part_path = root
            .join(".staging")
            .join(format!("rss-{}.part", sanitize_path_segment(&item_id)));
        assert!(!part_path.exists());
        assert!(engine
            .active_downloads
            .lock()
            .is_ok_and(|g| !g.contains_key(&item_id)));

        // Deleting a feed while another item downloads also cancels cleanly without leaving orphaned files.
        engine.item_action(&item_id, "queue").await.unwrap();
        let worker_engine2 = engine.clone();
        let dl_task2 = tokio::spawn(async move { worker_engine2.process_queue_batch(1).await });
        started_notify.notified().await;
        engine.delete_feed(&feed_id).await.unwrap();
        let _ = dl_task2.await.unwrap().unwrap();
        assert!(!part_path.exists());
        assert!(!root.join("Slow Feed").exists());
        assert!(db.get_rss_feed_item(&item_id).await.unwrap().is_none());
        srv.abort();
    }

    #[test]
    fn as69_xml_preserves_distinct_primary_title_entities_and_full_guid() {
        let rss = r#"<rss version="2.0" xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd">
          <channel>
            <title>Tom &amp; Jerry&apos;s Show</title>
            <item>
              <title>Ep &amp; 1</title>
              <itunes:title>Duplicate Subtitle</itunes:title>
              <guid>https://example.org/ep?a=1&amp;b=2</guid>
              <enclosure url="https://example.org/a.mp3" type="audio/mpeg" length="123" />
              <enclosure url="https://example.org/b.mp3" />
            </item>
          </channel>
        </rss>"#;
        let meta = FeedsDomain::parse_feed_with_metadata(rss);
        assert_eq!(meta.title.as_deref(), Some("Tom & Jerry's Show"));
        assert_eq!(meta.items.len(), 1);
        assert_eq!(meta.items[0].title, "Ep & 1");
        assert_eq!(
            meta.items[0].guid.as_deref(),
            Some("https://example.org/ep?a=1&b=2")
        );
        // Second enclosure without type/length must not inherit first enclosure's metadata.
        assert_eq!(meta.items[0].media_url, "https://example.org/b.mp3");
        assert!(meta.items[0].mime_type.is_none());
        assert!(meta.items[0].byte_length.is_none());

        let atom = r#"<feed xmlns:yt="http://www.youtube.com/xml/schemas/2015" xmlns:media="http://search.yahoo.com/mrss/">
          <entry>
            <yt:videoId>abcdefghijk</yt:videoId>
            <title>Tom&apos;s Video</title>
            <media:group><media:title>Tom&apos;s Video</media:title></media:group>
          </entry>
        </feed>"#;
        let entries = FeedsDomain::parse_youtube_atom_xml(atom);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].title, "Tom's Video");
    }

    #[test]
    fn as72_url_fallback_title_strips_query_and_secrets() {
        let cleaned = url_fallback_title("https://alice:pw@cdn.example/rss.xml?token=SECRET#frag");
        assert!(!cleaned.contains("SECRET"));
        assert!(!cleaned.contains("pw"));
        assert!(!cleaned.contains('?'));
        assert!(!cleaned.contains('#'));
        assert_eq!(cleaned, "https://cdn.example/rss.xml");
    }

    #[tokio::test]
    async fn as27_as71_as81_corrupt_receipt_isolated_and_auth_checked_on_delete() {
        let db = Database::open_in_memory().unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let cfg = FeedsDomainConfig {
            root_path: tmp.path().to_path_buf(),
            ..Default::default()
        };
        let engine = RssFeedEngine::new(cfg, db.clone(), EventBus::default());

        // AS-27: corrupt RSS receipt is isolated (remaining receipts still run) and surfaced as Err.
        db.set_kv("publication.rss.v1.corrupt", &json!("not-an-object"))
            .await
            .unwrap();
        assert!(engine.reconcile_pending_publications().await.is_err());

        // AS-81: failing authorize_commit blocks delete_file before recycling.
        db.upsert_rss_feed(&NewRssFeedInput {
            id: "f-auth".into(),
            title: "Auth Feed".into(),
            feed_url: "https://example.org/auth.xml".into(),
            enabled: true,
            poll_interval_secs: 300,
            ..Default::default()
        })
        .await
        .unwrap();
        let fpath = tmp.path().join("ep.mp3");
        std::fs::write(&fpath, b"keep-me").unwrap();
        db.upsert_rss_feed_item_discovered(&NewRssFeedItemInput {
            id: "i-auth".into(),
            feed_id: "f-auth".into(),
            item_guid: "g-auth".into(),
            title: "Ep".into(),
            media_url: "https://example.org/ep.mp3".into(),
            status: "downloaded".into(),
            ..Default::default()
        })
        .await
        .unwrap();
        db.mark_rss_item_downloaded("i-auth", None, &fpath.to_string_lossy(), 7)
            .await
            .unwrap();
        let res = engine
            .item_action_with_auth("i-auth", "delete_file", || {
                std::future::ready(Err(MonarrError::Policy("denied".into())))
            })
            .await;
        assert!(matches!(res, Err(MonarrError::Policy(_))));
        assert!(fpath.exists());
    }
}
