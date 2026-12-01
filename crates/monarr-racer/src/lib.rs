use async_trait::async_trait;
use chrono::Utc;
use monarr_core::config::{RacerConfig, RacerFilterConfig};
use monarr_core::{EventBus, Module, ModuleId, MonarrEvent, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use tracing::debug;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IrcAnnounce {
    pub tracker: String,
    pub title: String,
    pub download_url: String,
    pub size_bytes: u64,
    pub is_freeleech: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilterMatch {
    pub filter_name: String,
    pub delay_secs: u64,
    pub category: Option<String>,
}

/// Parse standard IRC `PRIVMSG` lines (`:nick!user@host PRIVMSG #chan :message`)
/// into `(sender_nick, channel, body)`.
pub fn parse_irc_privmsg(line: &str) -> Option<(String, String, String)> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    let rest = trimmed.strip_prefix(':')?;
    let (prefix, after_prefix) = rest.split_once(' ')?;
    let nick = prefix.split('!').next()?.to_string();
    let after_cmd = after_prefix.strip_prefix("PRIVMSG ")?;
    let (chan, msg) = after_cmd.split_once(" :")?;
    Some((nick, chan.to_string(), msg.to_string()))
}

pub fn evaluate_filters(
    announce: &IrcAnnounce,
    filters: &[RacerFilterConfig],
) -> Option<FilterMatch> {
    let size_mb = announce.size_bytes / (1024 * 1024);
    for f in filters {
        if !f.enabled {
            continue;
        }
        if let Some(ref tr) = f.tracker {
            if !announce.tracker.eq_ignore_ascii_case(tr) {
                continue;
            }
        }
        if f.freeleech_only && !announce.is_freeleech {
            continue;
        }
        if let Some(min) = f.min_size_mb {
            if size_mb < min {
                continue;
            }
        }
        if let Some(max) = f.max_size_mb {
            if size_mb > max {
                continue;
            }
        }
        if let Some(ref inc) = f.title_regex {
            let Ok(re) = Regex::new(inc) else {
                continue;
            };
            if !re.is_match(&announce.title) {
                continue;
            }
        }
        if let Some(ref exc) = f.exclude_regex {
            let Ok(re) = Regex::new(exc) else {
                continue;
            };
            if re.is_match(&announce.title) {
                continue;
            }
        }
        return Some(FilterMatch {
            filter_name: f.name.clone(),
            delay_secs: f.delay_secs,
            category: f.category.clone(),
        });
    }
    None
}

#[derive(Clone)]
pub struct RacerEngine {
    cfg: RacerConfig,
    events: EventBus,
}

impl RacerEngine {
    pub fn new(cfg: RacerConfig, events: EventBus) -> Self {
        Self { cfg, events }
    }

    pub fn process_announce(&self, announce: IrcAnnounce) -> Option<FilterMatch> {
        let matched = evaluate_filters(&announce, &self.cfg.filters)?;
        self.events.publish(MonarrEvent::ReleaseAnnounced {
            source: format!("racer:{}", matched.filter_name),
            tracker: announce.tracker,
            title: announce.title,
            download_url: announce.download_url,
            size_bytes: announce.size_bytes,
            is_freeleech: announce.is_freeleech,
            at: Utc::now(),
        });
        Some(matched)
    }
}

#[async_trait]
impl Module for RacerEngine {
    fn id(&self) -> ModuleId {
        ModuleId::Racer
    }

    fn display_name(&self) -> &'static str {
        "IRC & RSS Racer (autobrr)"
    }

    fn description(&self) -> &'static str {
        "Real-time IRC announce listener and fast RSS filter engine with freeleech/size/regex rules"
    }

    async fn run(&self, cancel: CancellationToken) -> Result<()> {
        debug!(
            networks = self.cfg.irc_networks.len(),
            filters = self.cfg.filters.len(),
            "racer module active"
        );
        cancel.cancelled().await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_irc_privmsg_and_matches_freeleech_filter() {
        let line = ":AnnounceBot!bot@irc.tracker.test PRIVMSG #announce :New: Dune.2024.2160p.REMUX [FL]\r\n";
        let (nick, chan, msg) = parse_irc_privmsg(line).unwrap();
        assert_eq!(nick, "AnnounceBot");
        assert_eq!(chan, "#announce");
        assert!(msg.contains("Dune.2024"));

        let filters = vec![RacerFilterConfig {
            name: "4k-fl".into(),
            enabled: true,
            tracker: Some("ptp".into()),
            title_regex: Some(r"(?i)2160p.*remux".into()),
            exclude_regex: Some(r"(?i)cam".into()),
            min_size_mb: Some(1000),
            max_size_mb: Some(100_000),
            freeleech_only: true,
            delay_secs: 0,
            category: Some("movies".into()),
        }];

        let ann = IrcAnnounce {
            tracker: "ptp".into(),
            title: "Dune.2024.2160p.REMUX".into(),
            download_url: "https://ptp.test/dl/1".into(),
            size_bytes: 50 * 1024 * 1024 * 1024,
            is_freeleech: true,
        };
        let hit = evaluate_filters(&ann, &filters).unwrap();
        assert_eq!(hit.filter_name, "4k-fl");
    }
}
