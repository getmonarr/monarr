use crate::ArrEcosystemRegistry;
use async_trait::async_trait;
use chrono::{Duration as ChronoDuration, Utc};
use monarr_core::config::LiveTvModuleConfig;
use monarr_core::{
    ArrModuleMeta, LifecycleCoordinator, LiveChannelSpec, Module, ModuleId, MonarrError, Result,
};
use monarr_db::Database;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;
use tracing::debug;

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
