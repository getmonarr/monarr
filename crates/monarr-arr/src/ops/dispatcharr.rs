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
        if !is_valid_http_stream_url(&ch.source_url) {
            return Err(MonarrError::Policy(
                "live channel source_url must be a valid http/https stream URL without unsafe schemes, credentials, loopback, NAT64/6to4, or metadata targets".into(),
            ));
        }
        if contains_control_chars(&ch.id)
            || contains_control_chars(&ch.name)
            || ch.epg_id.as_deref().is_some_and(contains_control_chars)
        {
            return Err(MonarrError::Policy(
                "live channel metadata cannot contain control characters or line breaks".into(),
            ));
        }
        let now_s = Utc::now().to_rfc3339();
        self.db
            .with_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(monarr_db::rusqlite::TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                let raw: Option<String> = monarr_db::rusqlite::OptionalExtension::optional(
                    tx.query_row(
                        "SELECT value_json FROM kv_settings WHERE key = 'livetv_channels'",
                        [],
                        |r| r.get(0),
                    ),
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                let mut list: Vec<LiveChannelSpec> = raw
                    .and_then(|s| serde_json::from_str(&s).ok())
                    .unwrap_or_default();
                list.retain(|existing| existing.id != ch.id);
                list.push(ch);
                list.sort_by_key(|c| c.number);
                let serialized = serde_json::to_string(&list)
                    .map_err(|e| MonarrError::Internal(e.to_string()))?;
                tx.execute(
                    "INSERT INTO kv_settings (key, value_json, updated_at)
                     VALUES ('livetv_channels', ?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at",
                    monarr_db::rusqlite::params![serialized, now_s],
                )
                .map_err(|e| MonarrError::Database(e.to_string()))?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(e.to_string()))?;
                Ok(list)
            })
            .await
    }

    pub async fn generate_m3u(&self) -> Result<String> {
        let channels = self.list_channels().await?;
        let mut out = String::from("#EXTM3U\n");
        for ch in channels {
            if !is_valid_http_stream_url(&ch.source_url) {
                continue;
            }
            let tvg_id = ch.epg_id.as_deref().unwrap_or(&ch.id);
            out.push_str(&format!(
                "#EXTINF:-1 tvg-id=\"{}\" tvg-chno=\"{}\" group-title=\"Monarr\",{}\n{}\n",
                escape_attr(tvg_id),
                ch.number,
                sanitize_m3u_display(&ch.name),
                ch.source_url.trim()
            ));
        }
        Ok(out)
    }

    pub async fn generate_xmltv(&self) -> Result<String> {
        let channels: Vec<LiveChannelSpec> = self
            .list_channels()
            .await?
            .into_iter()
            .filter(|ch| is_valid_http_stream_url(&ch.source_url))
            .collect();
        let items: Vec<_> = self
            .db
            .list_catalog_items(None)
            .await?
            .into_iter()
            .filter(|i| !i.kind.is_restricted())
            .collect();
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

fn contains_control_chars(s: &str) -> bool {
    s.chars().any(|c| c.is_control())
}

fn sanitize_m3u_display(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string()
}

fn is_blocked_stream_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_link_local()
                || v4 == std::net::Ipv4Addr::new(100, 100, 100, 200)
                || v4.is_unspecified()
        }
        std::net::IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_blocked_stream_ip(std::net::IpAddr::V4(mapped));
            }
            let segs = v6.segments();
            // Reject loopback, unspecified, link-local (fe80::/10), AWS IMDS (fd00:ec2::254),
            // NAT64 (64:ff9b::/96 & 64:ff9b:1::/48), 6to4 (2002::/16), and Teredo (2001:0::/32).
            v6.is_loopback()
                || v6.is_unspecified()
                || (segs[0] & 0xffc0) == 0xfe80
                || (segs[0] == 0xfd00 && segs[1] == 0x0ec2 && segs[7] == 0x0254)
                || (segs[0] == 0x0064 && segs[1] == 0xff9b)
                || segs[0] == 0x2002
                || (segs[0] == 0x2001 && segs[1] == 0x0000)
        }
    }
}

fn is_valid_http_stream_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    let Ok(url) = monarr_kernel::http::validate_http_url_with_policy(
        trimmed,
        monarr_kernel::http::IpScopePolicy::AllowPrivateButBlockMetadata,
    ) else {
        return false;
    };
    if !url.username().is_empty() || url.password().is_some() || url.port() == Some(0) {
        return false;
    }
    let Some(host) = url.host_str().filter(|h| !h.is_empty()) else {
        return false;
    };
    let clean = host.trim_matches(['[', ']']).trim_end_matches('.');
    if clean.eq_ignore_ascii_case("localhost") || clean.to_ascii_lowercase().ends_with(".localhost")
    {
        return false;
    }
    if let Ok(ip) = clean.parse::<std::net::IpAddr>() {
        if is_blocked_stream_ip(ip) {
            return false;
        }
    }
    true
}

fn unescape_attr(s: &str) -> String {
    s.replace("&quot;", "\"").replace("&amp;", "&")
}

fn escape_attr(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\'', "&apos;")
}

fn escape_xml(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .replace('&', "&amp;")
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn dispatcharr_m3u_rejects_unsafe_schemes_metadata_ssrf_and_crlf_injection() {
        let playlist = "\
#EXTM3U
#EXTINF:-1 tvg-id=\"ok\" tvg-logo=\"javascript:alert(1)\" tvg-chno=\"1\",Valid LAN
http://192.168.1.50:5004/auto/v1
#EXTINF:-1 tvg-id=\"file\",Local File
file:///etc/passwd
#EXTINF:-1 tvg-id=\"pipe\",Pipe Exec
pipe:///bin/sh -c id
#EXTINF:-1 tvg-id=\"js\",XSS
javascript:alert(1)
#EXTINF:-1 tvg-id=\"imds\",Cloud Metadata
http://169.254.169.254/latest/meta-data/
#EXTINF:-1 tvg-id=\"imds6\",Cloud Metadata V6
http://[fd00:ec2::254]/latest/meta-data/
#EXTINF:-1 tvg-id=\"creds\",Cred Leak
http://user:pass@stream.example.com/live.ts
#EXTINF:-1 tvg-id=\"ok2\" tvg-logo=\"https://cdn.example.com/logo.png\",Public HLS
https://cdn.example.com/live/index.m3u8
";
        let entries = parse_m3u_playlist(playlist);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].tvg_id.as_deref(), Some("ok"));
        assert!(entries[0].tvg_logo.is_none());
        assert_eq!(entries[1].tvg_id.as_deref(), Some("ok2"));
        assert_eq!(
            entries[1].tvg_logo.as_deref(),
            Some("https://cdn.example.com/logo.png")
        );

        let db = Database::open_in_memory().unwrap();
        let engine = LiveTvEngine::new(LiveTvModuleConfig::default(), db);

        // Unsafe scheme & CRLF injection must be rejected fail-closed on upsert.
        assert!(engine
            .upsert_channel(LiveChannelSpec {
                id: "bad-scheme".into(),
                number: 1,
                name: "Bad".into(),
                source_url: "file:///etc/passwd".into(),
                epg_id: None,
            })
            .await
            .is_err());
        assert!(engine
            .upsert_channel(LiveChannelSpec {
                id: "bad-imds".into(),
                number: 2,
                name: "IMDS".into(),
                source_url: "http://169.254.169.254/latest/meta-data/".into(),
                epg_id: None,
            })
            .await
            .is_err());
        assert!(engine
            .upsert_channel(LiveChannelSpec {
                id: "bad-crlf".into(),
                number: 3,
                name: "News\n#EXTINF:-1,Injected".into(),
                source_url: "https://cdn.example.com/ch3.m3u8".into(),
                epg_id: None,
            })
            .await
            .is_err());
    }

    #[tokio::test]
    async fn dispatcharr_xmltv_filters_restricted_catalog_titles_and_escapes_xml_attrs() {
        let db = Database::open_in_memory().unwrap();
        let now_str = Utc::now().to_rfc3339();
        // Seed a legacy restricted row directly via SQL (upsert_catalog_item fails closed on Adult)
        // and verify XMLTV never leaks its title.
        db.with_conn(move |conn| {
            conn.execute(
                "INSERT INTO catalog_items
                 (id, kind, title, year, monitored, quality_profile, root_path, status, metadata_json, created_at, updated_at)
                 VALUES (?1, 'adult', 'SECRET_RESTRICTED_TITLE_999', 2025, 0, 'hd', '/tmp/restricted', 'available', '{}', ?2, ?2)",
                monarr_db::rusqlite::params!["restricted-epg-1", now_str],
            )
            .map_err(|e| MonarrError::Database(e.to_string()))?;
            Ok(())
        })
        .await
        .unwrap();

        let engine = LiveTvEngine::new(LiveTvModuleConfig::default(), db);
        engine
            .upsert_channel(LiveChannelSpec {
                id: "ch-1".into(),
                number: 10,
                name: "News & \"Live\"".into(),
                source_url: "https://cdn.example.com/news.m3u8".into(),
                epg_id: Some("id&\"1\"".into()),
            })
            .await
            .unwrap();

        let xmltv = engine.generate_xmltv().await.unwrap();
        assert!(!xmltv.contains("SECRET_RESTRICTED_TITLE_999"));
        assert!(xmltv.contains("id=\"id&amp;&quot;1&quot;\""));
        assert!(!xmltv.contains("&amp;quot;"));
        let m3u = engine.generate_m3u().await.unwrap();
        assert!(m3u.contains("tvg-id=\"id&amp;&quot;1&quot;\""));
    }

    #[tokio::test]
    async fn as64_blocks_loopback_nat64_6to4_and_serializes_concurrent_upserts() {
        let db = Database::open_in_memory().unwrap();
        let engine = LiveTvEngine::new(LiveTvModuleConfig::default(), db);
        for bad in [
            "http://127.0.0.1:8080/stream.m3u8",
            "http://[::1]:8080/stream.m3u8",
            "http://[64:ff9b::169.254.169.254]/latest/meta-data",
            "http://[2002:a9fe:a9fe::]/latest/meta-data",
            "http://localhost:8080/live",
        ] {
            let err = engine
                .upsert_channel(LiveChannelSpec {
                    id: "bad".into(),
                    number: 1,
                    name: "Bad".into(),
                    source_url: bad.into(),
                    epg_id: None,
                })
                .await
                .unwrap_err();
            assert!(
                matches!(err, MonarrError::Policy(_)),
                "expected Policy for {bad}"
            );
        }

        let mut tasks = Vec::new();
        for i in 0..10u32 {
            let eng = engine.clone();
            tasks.push(tokio::spawn(async move {
                eng.upsert_channel(LiveChannelSpec {
                    id: format!("ch-{i}"),
                    number: i + 1,
                    name: format!("Channel {i}"),
                    source_url: format!("http://192.168.1.50:5004/ch/{i}"),
                    epg_id: None,
                })
                .await
                .unwrap();
            }));
        }
        for t in tasks {
            t.await.unwrap();
        }
        assert_eq!(engine.list_channels().await.unwrap().len(), 10);
    }
}
