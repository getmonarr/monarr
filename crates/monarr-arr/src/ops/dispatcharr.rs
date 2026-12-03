use crate::ArrEcosystemRegistry;
use async_trait::async_trait;
use chrono::{Duration as ChronoDuration, Utc};
use monarr_core::config::LiveTvModuleConfig;
use monarr_core::{
    ArrModuleMeta, LifecycleCoordinator, LiveChannelSpec, Module, ModuleId, MonarrError, Result,
};
use monarr_db::Database;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use tracing::debug;
use url::Url;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct M3uChannelEntry {
    pub tvg_id: Option<String>,
    pub tvg_name: Option<String>,
    pub tvg_logo: Option<String>,
    pub group_title: Option<String>,
    pub tvg_chno: Option<u32>,
    pub display_name: String,
    pub stream_url: String,
}

/// Live IPTV & virtual linear channel coordinator (Dispatcharr / Tunarr).
/// Generates valid `#EXTM3U` playlists and XMLTV EPG schedules backed by Monarr channels and library.
#[derive(Clone)]
pub struct LiveTvEngine {
    cfg: LiveTvModuleConfig,
    db: Database,
}

impl LiveTvEngine {
    pub fn new(cfg: LiveTvModuleConfig, db: Database) -> Self {
        Self { cfg, db }
    }

    pub async fn list_channels(&self) -> Result<Vec<LiveChannelSpec>> {
        let v = self.db.get_kv("livetv_channels").await?;
        let mut channels: Vec<LiveChannelSpec> = v
            .and_then(|x| serde_json::from_value(x).ok())
            .unwrap_or_default();
        channels.sort_by_key(|c| c.number);
        Ok(channels)
    }

    pub async fn upsert_channel(&self, ch: LiveChannelSpec) -> Result<Vec<LiveChannelSpec>> {
        let mut list = self.list_channels().await?;
        list.retain(|existing| existing.id != ch.id);
        list.push(ch);
        list.sort_by_key(|c| c.number);
        let val = serde_json::to_value(&list).map_err(|e| MonarrError::Internal(e.to_string()))?;
        self.db.set_kv("livetv_channels", &val).await?;
        Ok(list)
    }

    pub async fn generate_m3u(&self) -> Result<String> {
        let channels = self.list_channels().await?;
        let mut out = String::from("#EXTM3U\n");
        for ch in channels {
            let tvg_id = ch.epg_id.as_deref().unwrap_or(&ch.id);
            out.push_str(&format!(
                "#EXTINF:-1 tvg-id=\"{}\" tvg-chno=\"{}\" group-title=\"Monarr\",{}\n{}\n",
                escape_attr(tvg_id),
                ch.number,
                ch.name,
                ch.source_url
            ));
        }
        Ok(out)
    }

    pub async fn generate_xmltv(&self) -> Result<String> {
        let channels = self.list_channels().await?;
        let items = self.db.list_catalog_items(None).await?;
        let now = Utc::now();
        let mut out = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<tv generator-info-name=\"Monarr\">\n",
        );
        for ch in &channels {
            let cid = ch.epg_id.as_deref().unwrap_or(&ch.id);
            out.push_str(&format!(
                "  <channel id=\"{}\">\n    <display-name>{}</display-name>\n  </channel>\n",
                escape_attr(cid),
                escape_xml(&ch.name)
            ));
        }
        for (idx, ch) in channels.iter().enumerate() {
            let cid = ch.epg_id.as_deref().unwrap_or(&ch.id);
            let prog_title = items
                .get(idx % items.len().max(1))
                .map(|i| i.title.as_str())
                .unwrap_or(&ch.name);
            let start = now.format("%Y%m%d%H%M%S +0000");
            let stop = (now + ChronoDuration::hours(1)).format("%Y%m%d%H%M%S +0000");
            out.push_str(&format!(
                "  <programme start=\"{start}\" stop=\"{stop}\" channel=\"{}\">\n    <title>{}</title>\n  </programme>\n",
                escape_attr(cid),
                escape_xml(prog_title)
            ));
        }
        out.push_str("</tv>\n");
        Ok(out)
    }

    pub fn parse_m3u_playlist(m3u: &str) -> Vec<M3uChannelEntry> {
        parse_m3u_playlist(m3u)
    }
}

#[derive(Default)]
struct ParsedExtinf {
    tvg_id: Option<String>,
    tvg_name: Option<String>,
    tvg_logo: Option<String>,
    group_title: Option<String>,
    tvg_chno: Option<u32>,
    display_name: String,
}

/// Parse an `#EXTM3U` / `#EXTINF` playlist into validated channel entries, accepting
/// only well-formed `http://` or `https://` stream URLs and rejecting unsafe schemes.
pub fn parse_m3u_playlist(m3u: &str) -> Vec<M3uChannelEntry> {
    let mut entries = Vec::new();
    let mut pending: Option<ParsedExtinf> = None;

    for raw_line in m3u.lines() {
        let line = raw_line.trim().trim_start_matches('\u{feff}');
        if line.is_empty() {
            continue;
        }
        if let Some(extinf_rest) = line.strip_prefix("#EXTINF:") {
            pending = Some(parse_extinf_line(extinf_rest));
            continue;
        }
        if line.starts_with('#') {
            continue;
        }

        if let Some(meta) = pending.take() {
            if is_valid_http_stream_url(line) {
                let display_name = if meta.display_name.is_empty() {
                    meta.tvg_name.clone().unwrap_or_default()
                } else {
                    meta.display_name
                };
                entries.push(M3uChannelEntry {
                    tvg_id: meta.tvg_id,
                    tvg_name: meta.tvg_name,
                    tvg_logo: meta.tvg_logo,
                    group_title: meta.group_title,
                    tvg_chno: meta.tvg_chno,
                    display_name,
                    stream_url: line.to_string(),
                });
            }
        }
    }

    entries
}

fn parse_extinf_line(rest: &str) -> ParsedExtinf {
    let mut in_quotes: Option<char> = None;
    let mut split_idx: Option<usize> = None;
    for (idx, ch) in rest.char_indices() {
        match (in_quotes, ch) {
            (None, '"') | (None, '\'') => in_quotes = Some(ch),
            (Some(q), c) if q == c => in_quotes = None,
            (None, ',') => {
                split_idx = Some(idx);
                break;
            }
            _ => {}
        }
    }

    let (attr_part, display_name) = match split_idx {
        Some(idx) => (&rest[..idx], rest[idx + 1..].trim().to_string()),
        None => (rest, String::new()),
    };

    let mut parsed = ParsedExtinf {
        display_name,
        ..Default::default()
    };

    let bytes = attr_part.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let token_start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'=' {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            continue;
        }
        let key = attr_part[token_start..i].trim().to_ascii_lowercase();
        i += 1; // skip '='
        if i >= bytes.len() {
            break;
        }
        let val = if bytes[i] == b'"' || bytes[i] == b'\'' {
            let quote = bytes[i];
            i += 1;
            let val_start = i;
            while i < bytes.len() && bytes[i] != quote {
                i += 1;
            }
            let v = &attr_part[val_start..i];
            if i < bytes.len() && bytes[i] == quote {
                i += 1;
            }
            unescape_attr(v)
        } else {
            let val_start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            unescape_attr(&attr_part[val_start..i])
        };

        let val_trimmed = val.trim();
        if val_trimmed.is_empty() {
            continue;
        }
        match key.as_str() {
            "tvg-id" => parsed.tvg_id = Some(val_trimmed.to_string()),
            "tvg-name" => parsed.tvg_name = Some(val_trimmed.to_string()),
            "tvg-logo" => {
                if is_valid_http_stream_url(val_trimmed) {
                    parsed.tvg_logo = Some(val_trimmed.to_string());
                }
            }
            "group-title" => parsed.group_title = Some(val_trimmed.to_string()),
            "tvg-chno" => parsed.tvg_chno = val_trimmed.parse::<u32>().ok(),
            _ => {}
        }
    }

    parsed
}

fn is_valid_http_stream_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let Ok(url) = Url::parse(trimmed) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https") && url.host_str().is_some_and(|h| !h.is_empty())
}

fn unescape_attr(s: &str) -> String {
    s.replace("&quot;", "\"").replace("&amp;", "&")
}

fn escape_attr(s: &str) -> String {
    s.replace('"', "&quot;").replace('&', "&amp;")
}

fn escape_xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[async_trait]
impl LifecycleCoordinator for LiveTvEngine {
    fn meta(&self) -> ArrModuleMeta {
        ArrEcosystemRegistry::all_metadata()
            .into_iter()
            .find(|m| m.id == ModuleId::LiveTv)
            .expect("dispatcharr metadata registered")
    }

    async fn evaluate_dry_run(&self) -> Result<Value> {
        let list = self.list_channels().await?;
        Ok(json!({ "channel_count": list.len(), "channels": list }))
    }
}

#[async_trait]
impl Module for LiveTvEngine {
    fn id(&self) -> ModuleId {
        ModuleId::LiveTv
    }

    fn display_name(&self) -> &'static str {
        "Live IPTV & Virtual Channels (Dispatcharr/Tunarr)"
    }

    fn description(&self) -> &'static str {
        "M3U8 playlist and XMLTV EPG virtual channel guide backed by Monarr library"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        debug!(
            epg_refresh_secs = self.cfg.epg_refresh_secs,
            "dispatcharr live-tv module active"
        );
        cancel.cancelled().await;
        Ok(())
    }
}
