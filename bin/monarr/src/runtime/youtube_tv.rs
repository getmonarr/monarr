//! Monitored TV acquisition. Channel subscriptions are deliberately independent:
//! only an aired catalog episode can dispatch a video, never an arbitrary upload.
mod backfill;
mod edition;
use backfill::ReviewedUpload;
mod dub;
mod localized;
use super::*;
use chrono::{DateTime, Utc};
use monarr_arr::domains::youtube::{
    official_channels, validate_wanted_youtube_url, AutomaticLink, SpeechReview,
};
use monarr_core::{CatalogNode, CatalogNodeKind, NodeStatus, ProvenanceView};
use std::collections::{BTreeMap, HashSet};
use std::time::{Duration, Instant};

const LEGACY_AUTH_HOLD: &str = concat!(
    "YouTube asked the video downloader to sign in. A connected subscription account does not ",
    "sign in the downloader. Check the yt-dlp runtime and download cookies. ",
    "Automatic retries pause for one hour."
);
const COOLDOWN: &str = "tv.youtube.provider_cooldown";
const STATE: &str = "tv.youtube.state.";
const RETRY: &str = "tv.youtube.retry.";
type Retries = BTreeMap<String, i64>;

// Explicit operator request on a new episode. Never persist a playback
// exception, resume global maintenance, or apply it to the next player.
#[derive(Clone, PartialEq)]
pub(super) struct CompletedRequest {
    item: String,
    node: String,
    observed: Instant,
    issued: Instant,
    batch: Option<String>,
    matched: bool,
    automatic: bool,
}

impl CompletedRequest {
    fn applies(&self, item: &str, node: &str, observed: Option<Instant>) -> bool {
        self.item == item
            && self.node == node
            && observed == Some(self.observed)
            && self.issued.elapsed() < Duration::from_secs(600)
    }
}

fn enabled(cfg: &monarr_core::config::MediaConfig, item: &CatalogItem) -> bool {
    cfg.tv_automation_enabled
        && !cfg.tv_automation_dry_run
        && cfg.youtube_tv_auto_download
        && item.kind == MediaKind::Tv
        && (MediaManager::youtube_series(item) || cfg.youtube_tv_auto_link)
        && item.monitored
        && !matches!(item.status.as_str(), "unmonitored" | "retired")
        && (cfg.tv_canary_item_ids.iter().all(|id| id.trim().is_empty())
            || cfg.tv_canary_item_ids.iter().any(|id| id.trim() == item.id))
}

fn words(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '０'..='９' => char::from(b'0' + (c as u32 - '０' as u32) as u8),
            _ => c,
        })
        .collect::<String>()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

// Search rank alone cannot identify a video, even from the right creator.
// Reject promotional clips before making any additional player requests.
fn title_agrees(episode: &str, upload: &str) -> bool {
    let ep = words(episode);
    let video = words(upload);
    if ep.is_empty()
        || ep.chars().all(|c| c.is_ascii_digit())
        || video.split_whitespace().any(|w| {
            matches!(
                w,
                "shorts" | "trailer" | "teaser" | "promo" | "preview" | "livestream"
            ) || matches!(w, "compilation" | "highlights") && !ep.split_whitespace().any(|e| e == w)
        })
    {
        return false;
    }
    if ep == video {
        return true;
    }
    // A channel may localize an episode title. An explicit episode number at
    // the start of both titles is usable only alongside the exact upload day.
    if let (Some(a), Some(b)) = (
        episode.trim().strip_prefix('#'),
        upload.trim().strip_prefix('#'),
    ) {
        let number = |s: &str| {
            s.split(|c: char| !c.is_ascii_digit())
                .next()
                .and_then(|n| n.parse::<u32>().ok())
        };
        if number(a).is_some_and(|n| n > 0 && Some(n) == number(b)) {
            return true;
        }
    }
    ep.split_whitespace().count() >= 4
        && ep.chars().count() >= 12
        && format!(" {video} ").contains(&format!(" {ep} "))
        && !video.contains(" more ")
        && !video.ends_with(" more")
}

fn episode_query(series: &str, episode: &str) -> String {
    if MediaManager::russian_youtube_edition(series) {
        // The directory's language tag isn't part of the series name.
        format!("{} {episode}", series.trim_end_matches(" (RU)"))
    } else if words(episode).contains(&words(series)) {
        episode.to_owned()
    } else {
        format!("{series} {episode}")
    }
}

enum ListedEpisode {
    Standard,
    Russian(u32),
}

fn listed_episode(series: &str, node: &CatalogNode, title: &str) -> Option<ListedEpisode> {
    if MediaManager::russian_youtube_edition(series) {
        return MediaManager::russian_youtube_episode(series, node, title)
            .map(ListedEpisode::Russian);
    }
    (title_agrees(&node.title, title)
        || MediaManager::branded_youtube_episode(series, &node.title, title))
    .then_some(ListedEpisode::Standard)
}

fn upload_matches(
    series: &str,
    node: &CatalogNode,
    listed: ListedEpisode,
    title: &str,
    date: &str,
    seconds: u64,
) -> bool {
    if seconds == 0 {
        return false;
    }
    let (Some(air), Ok(upload)) = (
        node.air_or_release_at,
        chrono::NaiveDate::parse_from_str(date, "%Y%m%d"),
    ) else {
        return false;
    };
    let days = (air.date_naive() - upload).num_days().abs();
    if let ListedEpisode::Russian(number) = listed {
        // Premiere uploads can include additional material. Bound it by the
        // catalog runtime in minutes and exclude shorts and long collections.
        let runtime = &node.domain_meta["runtime"];
        let limit = if runtime.is_null() {
            3600
        } else {
            let minutes = runtime.as_u64().unwrap_or_default().min(15);
            (minutes * 4 * 60 + 30).min(3600)
        };
        return days == 0
            && (181..=limit).contains(&seconds)
            && MediaManager::russian_youtube_episode(series, node, title) == Some(number);
    }
    // UTC and the catalog's local broadcast day can differ across midnight.
    if days <= 1 && MediaManager::branded_youtube_episode(series, &node.title, title) {
        return true;
    }
    title_agrees(&node.title, title)
        && (days == 0
            || (days == 1
                && words(&node.title) == words(title)
                && words(title).split_whitespace().count() >= 4))
}

fn airing(n: &CatalogNode) -> String {
    format!(
        "{} {}",
        n.air_or_release_at
            .map(|d| d.date_naive())
            .unwrap_or_default(),
        words(&n.title)
    )
}

fn next_episode<'a>(
    nodes: &'a [CatalogNode],
    held: &HashSet<String>,
    retries: &Retries,
    now: DateTime<Utc>,
) -> Option<&'a CatalogNode> {
    select_episode(nodes, held, retries, now, None)
}

fn eligible_episodes<'a>(
    nodes: &'a [CatalogNode],
    held: &HashSet<String>,
    now: DateTime<Utc>,
) -> impl Iterator<Item = &'a CatalogNode> {
    let seasons: HashSet<_> = nodes
        .iter()
        .filter(|n| {
            matches!(
                n.node_kind,
                CatalogNodeKind::Season | CatalogNodeKind::Special
            ) && n.monitored
                && n.status != NodeStatus::Unmonitored
        })
        .map(|n| &n.id)
        .collect();
    let covered: HashSet<_> = nodes
        .iter()
        .filter(|n| {
            n.node_kind == CatalogNodeKind::Episode
                && (held.contains(&n.id)
                    || !matches!(
                        n.status,
                        NodeStatus::Missing | NodeStatus::Wanted | NodeStatus::Unmonitored
                    )
                    || !n.domain_meta["episode_file_id"].is_null()
                    || !n.domain_meta["dated_tv_file_id"].is_null())
        })
        .map(airing)
        .collect();
    nodes.iter().filter(move |n| {
        n.node_kind == CatalogNodeKind::Episode
            && n.monitored
            && matches!(n.status, NodeStatus::Missing | NodeStatus::Wanted)
            && n.parent_node_id
                .as_ref()
                .is_none_or(|p| seasons.contains(p))
            && n.air_or_release_at.is_some_and(|d| d <= now)
            && n.index_number.is_some()
            && n.secondary_index.is_some()
            && !words(&n.title).is_empty()
            && !covered.contains(&airing(n))
    })
}

fn select_episode<'a>(
    nodes: &'a [CatalogNode],
    held: &HashSet<String>,
    retries: &Retries,
    now: DateTime<Utc>,
    only: Option<&str>,
) -> Option<&'a CatalogNode> {
    eligible_episodes(nodes, held, now)
        .filter(|n| {
            only.is_none_or(|id| n.id == id)
                && retries
                    .get(&airing(n))
                    .is_none_or(|at| *at <= now.timestamp())
        })
        .max_by_key(|n| {
            // Prioritize premieres. Work older seasons from the beginning.
            let recent = n
                .air_or_release_at
                .filter(|d| now - *d <= chrono::Duration::days(7));
            (
                recent,
                n.index_number != Some(0),
                std::cmp::Reverse((n.index_number, n.secondary_index, &n.id)),
            )
        })
}

// Keep all holds in the persistent map. A local approval applies to one
// episode ID, even if another episode has the same airing key.
fn speech_deadline(node: &CatalogNode, channel: &str, retries: &Retries, now: i64) -> Option<i64> {
    let at = *retries.get(&airing(node))?;
    (node.domain_meta["edition_upload"]["channel_id"] == channel
        && (86401..=604800).contains(&at.saturating_sub(now)))
    .then_some(at)
}

// Successful downloads keep a short-lived reservation. It must not
// become the next retry time for a completely different missing episode.
fn pending_retry(
    nodes: &[CatalogNode],
    retries: &Retries,
    now: DateTime<Utc>,
) -> Option<(i64, usize, bool)> {
    let mut next = i64::MAX;
    let mut count = 0;
    let mut speech = true;
    for n in eligible_episodes(nodes, &HashSet::new(), now) {
        let at = *retries.get(&airing(n))?;
        if at <= now.timestamp() {
            return None;
        }
        next = next.min(at);
        count += 1;
        // Only speech deferrals last longer than a day. Use neutral wording
        // once the remaining delay is indistinguishable from another hold.
        speech &= n.domain_meta["edition_upload"].is_object()
            && at.saturating_sub(now.timestamp()) > 86400;
    }
    (count > 0).then_some((next, count, speech))
}

// A provider-wide challenge must not trigger the same failed request for
// every missing episode. A private or unavailable video only holds its airing.
fn retry_policy(error: &str) -> (i64, Option<i64>, &'static str) {
    if error.contains("Could not confirm spoken Russian")
        || error.contains("Conflicting speech language")
    {
        // Let the rest of this series finish before retrying a sparse or
        // incorrectly labelled upload. Do not redownload it every hour.
        (604800,None,"Russian speech could not be confirmed. This episode is held for seven days. Other episodes will still be checked.")
    } else if error.contains("Sign in to confirm")
        || error.contains("HTTP Error 401")
        || error.contains("YouTube authentication needs attention")
    {
        (
            86400,
            Some(3600),
            "YouTube asked the downloader to sign in. Automatic checks pause for an hour. The affected episode will retry in a day. Check the download cookies if this continues.",
        )
    } else if error.contains("HTTP Error 429") {
        (
            1800,
            Some(1800),
            "YouTube is limiting requests. Automatic checks will resume after a 30-minute pause.",
        )
    } else if error.contains("HTTP Error 403") {
        (
            7200,
            None,
            "YouTube refused this video. Other episodes will still be checked.",
        )
    } else if error.contains("Private video") || error.contains("This video is not available") {
        (
            86400,
            None,
            "This video is private or unavailable. Other episodes will still be checked.",
        )
    } else {
        (
            3600,
            None,
            "Source verification or download failed. Monarr will retry later.",
        )
    }
}

// Older versions retried the blocked episode as soon as the shared pause
// ended. Carry forward only an unambiguous legacy sign-in failure. Never
// change the provider deadline or postpone another episode on that title.
fn previous_auth_retry(retries: &mut Retries, state: &Value, now: i64) {
    if state["state"] != "error" || state["message"] != LEGACY_AUTH_HOLD {
        return;
    }
    let Some(failed) = state["at"].as_i64() else {
        return;
    };
    if !(0..86400).contains(&now.saturating_sub(failed)) {
        return;
    }
    let mut hits = retries
        .values_mut()
        .filter(|end| (3598..=3600).contains(&end.saturating_sub(failed)));
    let Some(hit) = hits.next() else { return };
    if hits.next().is_none() {
        *hit = failed.saturating_add(86400);
    }
}

fn metadata_due(item: &CatalogItem, empty: bool, now: DateTime<Utc>) -> bool {
    // Never discover an identity by title alone on a channel link.
    let stable = ["tvmaze_id", "tvdb_id", "tmdb_id", "imdb_id"]
        .iter()
        .any(|k| {
            let id = &item.metadata_json[*k];
            id.as_u64().is_some_and(|v| v > 0)
                || id
                    .as_str()
                    .is_some_and(|v| !v.trim().is_empty() && v != "0")
        });
    if !stable {
        return false;
    }
    let stamp = item.metadata_json["metadata_refreshed_at"]
        .as_str()
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok());
    let ended = item.metadata_json["series_status"]
        .as_str()
        .is_some_and(|s| s.eq_ignore_ascii_case("ended"));
    if ended && !empty {
        return false;
    }
    stamp.is_none_or(|t| {
        now.signed_duration_since(t) >= chrono::Duration::hours(if empty { 1 } else { 12 })
    })
}

fn episode_status(nodes: &[CatalogNode], now: DateTime<Utc>) -> Option<Value> {
    let mut eps = nodes
        .iter()
        .filter(|n| n.node_kind == CatalogNodeKind::Episode)
        .peekable();
    if eps.peek().is_none() {
        return Some(
            json!({"state":"waiting","message":"Waiting for episode metadata. Check the series provider IDs if no episodes appear."}),
        );
    }
    if !eps.any(|n| n.monitored && n.status != NodeStatus::Unmonitored) {
        return Some(
            json!({"state":"waiting","message":"No episodes are monitored. Choose a season or episode to monitor."}),
        );
    }
    if next_episode(nodes, &HashSet::new(), &Retries::new(), now).is_some() {
        return None;
    }
    if nodes.iter().any(|n| {
        n.node_kind == CatalogNodeKind::Episode
            && n.monitored
            && matches!(n.status, NodeStatus::Missing | NodeStatus::Wanted)
            && n.air_or_release_at.is_none_or(|d| d <= now)
    }) {
        return Some(
            json!({"state":"waiting","message":"Some episodes are held. Check season monitoring, release dates and existing files."}),
        );
    }
    Some(json!({"state":"current","message":"Watching for newly released episodes."}))
}

impl MonarrRuntime {
    fn completed_playback(&self) -> Option<Instant> {
        #[cfg(feature = "plex")]
        if self.media.is_stream_deferred() {
            return self.plex.completed_direct_play_since();
        }
        None
    }

    pub(super) fn youtube_completion_request(
        &self,
        item: &CatalogItem,
        node: &CatalogNode,
        automatic: bool,
    ) -> Result<CompletedRequest> {
        let cfg = self.media.media_cfg();
        let observed = self.completed_playback().filter(|_| {
            enabled(&cfg, item)
                && (if automatic {
                    cfg.youtube_tv_auto_link && !MediaManager::youtube_series(item)
                } else {
                    MediaManager::russian_youtube_edition(&item.title)
                })
                && node.catalog_item_id == item.id
                && node.node_kind == CatalogNodeKind::Episode
                && node.monitored
                && matches!(node.status, NodeStatus::Wanted | NodeStatus::Missing)
                && node.air_or_release_at.is_some_and(|air| air <= Utc::now())
        }).ok_or_else(|| MonarrError::Policy(
            "A stable completed Direct Play session and an eligible monitored episode are required.".into()))?;
        Ok(CompletedRequest {
            item: item.id.clone(),
            node: node.id.clone(),
            observed,
            issued: Instant::now(),
            batch: None,
            matched: false,
            automatic,
        })
    }

    /// Schedule one existing gap under the same observed completed player.
    /// No provider, feed, video or replacement episode data comes from the request.
    pub(super) async fn queue_completed_lookup(
        &self,
        item: &CatalogItem,
        id: &str,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("youtube_tv_auto_link")
            .await?;
        let node = self
            .db
            .list_catalog_nodes(&item.id)
            .await?
            .into_iter()
            .find(|n| n.id == id)
            .ok_or_else(|| MonarrError::NotFound("Episode not found.".into()))?;
        let request = self.youtube_completion_request(item, &node, true)?;
        let mut pending = self
            .youtube_completed_request
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if pending.as_ref().is_some_and(|r| {
            r.observed == request.observed && r.issued.elapsed() < Duration::from_secs(600)
        }) {
            return Err(MonarrError::Policy(
                "A completed-playback episode check is already pending.".into(),
            ));
        }
        *pending = Some(request);
        Ok(json!({"queued":true,"catalog_item_id":item.id,"node_id":node.id}))
    }

    fn completed_request(&self) -> Option<CompletedRequest> {
        let observed = self.completed_playback()?;
        let request = self.youtube_completed_request.lock().ok()?.clone()?;
        request
            .applies(&request.item, &request.node, Some(observed))
            .then_some(request)
    }

    fn completed_match(&self, item: &str, node: &str) -> bool {
        self.completed_request()
            .is_some_and(|r| r.matched && r.item == item && r.node == node)
    }

    pub(super) async fn youtube_tv_summary(
        &self,
        prov: &ProvenanceView,
        val: &Value,
    ) -> Result<Value> {
        let item = &prov.item;
        let matched = prov
            .nodes
            .iter()
            .filter(|n| {
                n.node_kind == CatalogNodeKind::Episode
                    && matches!(n.status, NodeStatus::Available | NodeStatus::Upgradeable)
            })
            .count();
        let unlinked = val["files"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|f| f["node_ids"].as_array().is_none_or(Vec::is_empty))
            .count();
        let cfg = self.media.media_cfg();
        let pending = self.media.youtube_matching_pending().await
            && !self.completed_request().is_some_and(|r| {
                r.item == item.id
                    && r.matched
                    && (r.batch.is_some()
                        || prov.nodes.iter().all(|n| {
                            n.id == r.node
                                || !n.monitored
                                || !matches!(n.status, NodeStatus::Wanted | NodeStatus::Missing)
                        }))
            });
        let now = Utc::now();
        let linked = val["official_youtube_channels"]
            .as_array()
            .is_some_and(|a| !a.is_empty());
        let auto = if !linked && cfg.youtube_tv_auto_link {
            self.youtube.automatic_link(item).await?
        } else {
            None
        };
        let active = enabled(&cfg, item)
            && (linked || auto.is_some())
            && self.gate(ModuleId::MediaFeeds).is_ok()
            && self.gate(ModuleId::MediaTv).is_ok();
        let mut summary = if !item.monitored
            || matches!(item.status.as_str(), "retired" | "unmonitored")
        {
            json!({"state":"paused","message":"This series is unmonitored. No episodes will be downloaded."})
        } else if !linked && auto.is_none() && enabled(&cfg, item) && cfg.youtube_tv_auto_link {
            self.db.get_kv(&format!("{STATE}{}", item.id)).await?
                .filter(|state| state["state"] == "needs_channel" || state["state"] == "verifying")
                .unwrap_or_else(||json!({"state":"verifying","message":"Waiting for an official publisher and language check."}))
        } else if !linked && auto.is_none() && !cfg.youtube_tv_auto_link {
            json!({"state":"needs_channel","message":"Link an official channel or enable automatic channel linking for monitored TV."})
        } else if !cfg.tv_automation_enabled
            || cfg.tv_automation_dry_run
            || self.gate(ModuleId::MediaFeeds).is_err()
        {
            json!({"state":"paused","message":"Check TV automation, dry run and the YouTube module."})
        } else if pending {
            json!({"state":"matching","message":"Verifying existing files. Downloads will wait until the local scan finishes."})
        } else if !active {
            json!({"state":"paused","message":"Automatic YouTube downloads are paused for this series."})
        } else if let Some(state) = episode_status(&prov.nodes, now) {
            state
        } else if let Some(hold) = self.youtube_provider_hold(now).await? {
            hold
        } else {
            let prior = self.db.get_kv(&format!("{STATE}{}", item.id)).await?;
            let retries = self.youtube_retries(&item.id, now).await?;
            if let Some(state) = prior.as_ref().filter(|s| {
                matches!(s["state"].as_str(), Some("searching" | "downloading"))
                    && s["at"].as_i64().is_some_and(|t| now.timestamp() - t < 600)
            }) {
                state.clone()
            } else if let Some((retry_at, count, speech)) =
                pending_retry(&prov.nodes, &retries, now)
            {
                if let Some(mut status) = prior.filter(|s| !speech && s["state"] == "error") {
                    status["retry_at"] = json!(retry_at);
                    status
                } else {
                    let mut message = if speech {
                        if count == 1 {
                            "Russian speech could not be confirmed for one episode.".to_string()
                        } else {
                            format!("Russian speech could not be confirmed for {count} episodes.")
                        }
                    } else {
                        "Waiting to retry missing episodes.".to_string()
                    };
                    if let Some(t) = DateTime::from_timestamp(retry_at, 0) {
                        message.push_str(&format!(
                            " Next check from {} UTC.",
                            t.format("%b %d, %H:%M")
                        ));
                    }
                    json!({"state":"waiting","message":message,"retry_at":retry_at})
                }
            } else {
                prior.filter(|s|s["state"] != "needs_channel" && s["state"] != "verifying"
                    && s["at"].as_i64().is_some_and(|t|now.timestamp()-t < 3600))
                    .unwrap_or_else(||json!({"state":"waiting","message":"Queued for an official channel check."}))
            }
        };
        if let Some(link) = auto {
            summary["automatic_link"] = json!(link);
        }
        summary["matching_pending"] = json!(pending);
        summary["downloads_enabled"] = json!(active);
        summary["supplemental"] = json!(!MediaManager::youtube_series(item));
        summary["matched"] = json!(matched);
        summary["unmatched_files"] = json!(unlinked);
        Ok(summary)
    }

    async fn youtube_provider_hold(&self, now: DateTime<Utc>) -> Result<Option<Value>> {
        Ok(self.db.get_kv(COOLDOWN).await?.filter(|s| {
            s["retry_at"]
                .as_i64()
                .is_some_and(|until| until > now.timestamp())
        }))
    }

    async fn youtube_retries(&self, id: &str, now: DateTime<Utc>) -> Result<Retries> {
        let mut retries: Retries = self
            .db
            .get_kv(&format!("{RETRY}{id}"))
            .await?
            .map(serde_json::from_value)
            .transpose()
            .map_err(|e| MonarrError::Database(e.to_string()))?
            .unwrap_or_default();
        if retries
            .values()
            .any(|t| (0..86400).contains(&now.timestamp().saturating_sub(*t)))
        {
            if let Some(state) = self.db.get_kv(&format!("{STATE}{id}")).await? {
                previous_auth_retry(&mut retries, &state, now.timestamp());
            }
        }
        retries.retain(|_, until| *until > now.timestamp());
        Ok(retries)
    }

    async fn youtube_tv_state(&self, id: &str, state: &str, message: &str) -> Result<()> {
        let key = format!("{STATE}{id}");
        if self.db.get_kv(&key).await?.is_some_and(|old| {
            old["state"] == state
                && old["message"] == message
                && old["at"]
                    .as_i64()
                    .is_some_and(|t| Utc::now().timestamp() - t < 900)
        }) {
            return Ok(());
        }
        self.db
            .set_kv(
                &key,
                &json!({"state":state,"message":message,"at":Utc::now().timestamp()}),
            )
            .await
    }

    // One sequential worker per serving runtime. Match the library before any
    // provider call, rotate shows fairly, then attempt at most one episode.
    pub(super) async fn run_youtube_tv(self: Arc<Self>) {
        let mut last = String::new();
        let mut last_discovery = String::new();
        let mut checked_identities = None;
        loop {
            let seconds = if self.media.youtube_matching_pending().await {
                10
            } else {
                20
            };
            tokio::select! {
                _ = self.core_cancel.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs(seconds)) => {}
            }
            let mut scoped = if self.media.is_stream_deferred() {
                let Some(request) = self.completed_request() else {
                    continue;
                };
                Some(request)
            } else {
                None
            };
            if self.gate(ModuleId::MediaTv).is_err()
                || self.gate(ModuleId::MediaFeeds).is_err()
                || self
                    .ensure_tv_mutations_allowed("youtube_tv_match")
                    .await
                    .is_err()
            {
                continue;
            }
            if let Some(request) = scoped {
                scoped = match self.prepare_edition_turn(request).await {
                    Ok(Some(turn)) => Some(turn),
                    Ok(None) => continue,
                    Err(e) => {
                        warn!(error=%e, "Edition scan deferred");
                        continue;
                    }
                };
            }
            // Reconcile before the first local scan and periodically catch
            // provider IDs learned between scans. Never fetch on a failed pass.
            if scoped.is_none()
                && checked_identities
                    .is_none_or(|at: std::time::Instant| at.elapsed() >= Duration::from_secs(900))
            {
                if let Err(e) = self.media.reconcile_tv_identities().await {
                    warn!(error=%e,"TV identity reconciliation deferred");
                    continue;
                }
                checked_identities = Some(std::time::Instant::now());
            }
            if let Err(e) = self
                .youtube_tv_tick(&mut last, &mut last_discovery, scoped.as_ref())
                .await
            {
                warn!(error = %e, "YouTube TV reconciliation deferred");
            }
            // Consume an explicit automatic check even if there was no match.
            // A failed lookup must not become a standing playback exemption.
            if let Some(request) = scoped.filter(|r| r.automatic) {
                let mut pending = self
                    .youtube_completed_request
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if pending
                    .as_ref()
                    .is_some_and(|r| r.issued == request.issued && r.automatic)
                {
                    *pending = None;
                }
            }
        }
    }

    async fn youtube_tv_tick(
        &self,
        last: &mut String,
        last_discovery: &mut String,
        scoped: Option<&CompletedRequest>,
    ) -> Result<()> {
        let cfg = self.media.media_cfg();
        if !cfg.tv_automation_enabled || cfg.tv_automation_dry_run {
            return Ok(());
        }
        let mut shows = if let Some(request) = scoped {
            if !request.matched {
                if request.automatic {
                    // Regular TV retains the complete local coverage check, including
                    // paired releases and pending transfers. Never reconcile siblings
                    // or run global scans during a completed-session request.
                    let Some(item) = self.db.get_catalog_item(&request.item).await? else {
                        return Ok(());
                    };
                    if !cfg.youtube_tv_auto_link
                        || !enabled(&cfg, &item)
                        || !self.media.is_stream_deferred()
                        || self.completed_playback() != Some(request.observed)
                        || !official_channels(&item, &self.db.list_external_ids(&item.id).await?)?
                            .is_empty()
                    {
                        return Ok(());
                    }
                    let nodes = self.db.list_catalog_nodes(&item.id).await?;
                    let local = self.media.youtube_local_coverage(&item, &nodes).await?;
                    if select_episode(
                        &nodes,
                        &local,
                        &Retries::new(),
                        Utc::now(),
                        Some(&request.node),
                    )
                    .is_none()
                    {
                        return Ok(());
                    }
                } else if !self
                    .media
                    .reconcile_youtube_episode_files(&request.item, &request.node)
                    .await?
                {
                    return Ok(());
                }
                let mut current = self
                    .youtube_completed_request
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if let Some(active) = current.as_mut().filter(|r| *r == request) {
                    active.matched = true;
                }
            }
            if !self.completed_match(&request.item, &request.node) {
                return Ok(());
            }
            self.db
                .get_catalog_item(&request.item)
                .await?
                .into_iter()
                .collect()
        } else {
            self.media.reconcile_dated_tv_files().await?;
            if !cfg.youtube_tv_auto_download || self.media.youtube_matching_pending().await {
                return Ok(());
            }
            self.db.list_catalog_items(Some(MediaKind::Tv)).await?
        };
        let only = scoped.map(|r| r.node.as_str());
        shows.retain(|i| enabled(&cfg, i));
        shows.sort_by(|a, b| a.id.cmp(&b.id));
        let now = Utc::now();
        let cooling = self.youtube_provider_hold(now).await?.is_some();
        let mut automatic = HashSet::new();
        if let Some(request) = scoped.filter(|r| r.automatic) {
            let [item] = shows.as_slice() else {
                return Ok(());
            };
            if cooling
                || !cfg.youtube_tv_auto_link
                || !self.completed_match(&item.id, &request.node)
            {
                return Ok(());
            }
            let Some(link) = self.youtube.refresh_automatic_link(item).await? else {
                self.youtube_tv_state(
                    &item.id,
                    "needs_channel",
                    "Could not verify this edition and publisher.",
                )
                .await?;
                return Ok(());
            };
            if link.language != "en" || !self.completed_match(&item.id, &request.node) {
                return Ok(());
            }
            automatic.insert(item.id.clone());
        } else if cfg.youtube_tv_auto_link && scoped.is_none() && !shows.is_empty() {
            if let Err(e) =
                self.youtube
                    .recover_automatic_episodes(
                        |item| async move { self.media.lock_item_dispatch(&item).await },
                        |item, node| async move {
                            self.check_automatic_coverage(&item, &node, false).await
                        },
                    )
                    .await
            {
                warn!(error=%e,"Automatic YouTube recovery deferred");
            }
            let schedule = self.youtube.automatic_link_schedule().await?;
            automatic.extend(
                schedule
                    .iter()
                    .filter(|(_, linked)| **linked)
                    .map(|(id, _)| id.clone()),
            );
            // One new or expired association per tick. A directory failure
            // must not stall shows with working manual links.
            if !cooling {
                // A failed lookup can expire before we finish a large library.
                // Rotate independently of successful episode selections.
                let offset = shows.partition_point(|i| i.id.as_str() <= last_discovery.as_str());
                if let Some(item) = shows[offset..]
                    .iter()
                    .chain(&shows[..offset])
                    .find(|item| !schedule.contains_key(&item.id))
                {
                    if self.core_cancel.is_cancelled() || self.media.is_stream_deferred() {
                        return Ok(());
                    }
                    self.ensure_tv_mutations_allowed("youtube_tv_auto_link")
                        .await?;
                    last_discovery.clone_from(&item.id);
                    match self.youtube.refresh_automatic_link(item).await {
                        Ok(Some(_)) => {
                            automatic.insert(item.id.clone());
                        }
                        Ok(None) | Err(MonarrError::Policy(_)) => {
                            self.youtube_tv_state(&item.id,"needs_channel","Could not confirm a unique publisher and audio language. Check the series ID and language, or link a verified channel.").await?;
                        }
                        Err(MonarrError::Network(_)) => {
                            self.youtube_tv_state(&item.id,"verifying","Channel verification is temporarily unavailable. Monarr will retry.").await?;
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
        }
        let offset = shows.partition_point(|i| i.id.as_str() <= last.as_str());
        shows.rotate_left(offset);
        let mut refreshed = false;
        for item in shows {
            if !automatic.contains(&item.id) && !MediaManager::youtube_series(&item) {
                continue;
            }
            if self.core_cancel.is_cancelled() {
                break;
            }
            let Ok(allowed) = official_channels(&item, &self.db.list_external_ids(&item.id).await?)
            else {
                self.youtube_tv_state(
                    &item.id,
                    "needs_channel",
                    "Check this series’ official channel IDs.",
                )
                .await?;
                continue;
            };
            let auto = if allowed.is_empty() && automatic.contains(&item.id) {
                self.youtube.automatic_link(&item).await?
            } else {
                None
            };
            if scoped.is_some_and(|r| r.automatic != auto.is_some()) {
                continue;
            }
            let allowed = match &auto {
                Some(link) => vec![link.channel_id.clone()],
                None if allowed.is_empty() => continue,
                None => allowed,
            };
            if scoped.is_none() && self.refresh_edition(&item, &allowed).await? {
                self.media.request_youtube_matching().await;
                return Ok(());
            }
            let nodes = self.db.list_catalog_nodes(&item.id).await?;
            let key = format!("{RETRY}{}", item.id);
            // A new channel invalidates negative searches, never the ownership
            // checks or provider-wide backoff. Retain existing retries at upgrade.
            let sources_key = format!("tv.youtube.channels.{}", item.id);
            let mut links = allowed.clone();
            links.sort_unstable();
            let sources = match &auto {
                Some(link) => json!({"automatic":link.channel_id,"language":link.language}),
                None => json!(links),
            };
            let previous = self.db.get_kv(&sources_key).await?;
            if previous.as_ref() != Some(&sources) {
                if previous.is_some() {
                    self.db.delete_kv(&key).await?;
                }
                self.db.set_kv(&sources_key, &sources).await?;
            }
            // Give empty and stale linked catalogs one bounded refresh per tick,
            // even when the main TV metadata queue is saturated.
            let empty = !nodes
                .iter()
                .any(|n| n.node_kind == CatalogNodeKind::Episode);
            if scoped.is_none() && !refreshed && metadata_due(&item, empty, now) {
                let stamp = format!("tv.youtube.catalog.{}", item.id);
                let next = self
                    .db
                    .get_kv(&stamp)
                    .await?
                    .and_then(|n| n.as_i64())
                    .unwrap_or(0);
                if next <= now.timestamp() {
                    refreshed = true;
                    self.db
                        .set_kv(&stamp, &json!(now.timestamp() + 3600))
                        .await?;
                    let result = self
                        .media
                        .refresh_tv_series_metadata(Some(&item.id))
                        .await?;
                    if result["episodes_upserted"].as_u64().is_some_and(|v| v > 0) {
                        self.media.request_youtube_matching().await;
                        return Ok(());
                    }
                }
            }
            if cooling || empty {
                continue;
            }
            let mut retries = self.youtube_retries(&item.id, now).await?;
            let review = match (scoped, auto.as_ref(), allowed.as_slice()) {
                (None, None, [channel])
                    if MediaManager::youtube_series(&item)
                        && MediaManager::russian_youtube_edition(&item.title) =>
                {
                    eligible_episodes(&nodes, &HashSet::new(), now).find_map(|node| {
                        let at = speech_deadline(node, channel, &retries, now.timestamp())?;
                        SpeechReview::pending(&item, node, channel, at)
                            .map(|r| (node.id.as_str(), r))
                    })
                }
                _ => None,
            };
            if review.is_none()
                && select_episode(&nodes, &HashSet::new(), &retries, now, only).is_none()
            {
                continue;
            }
            last.clone_from(&item.id);
            let completed = only
                .filter(|n| self.completed_match(&item.id, n))
                .map(|_| item.id.as_str());
            let Some(mut held) = self.media.youtube_tv_reservations(&item, completed).await? else {
                self.youtube_tv_state(
                    &item.id,
                    "waiting",
                    "Waiting for storage, playback or a transfer hold to clear.",
                )
                .await?;
                continue;
            };
            held.extend(self.media.youtube_local_coverage(&item, &nodes).await?);
            let selected = review.and_then(|(id, request)| {
                select_episode(&nodes, &held, &Retries::new(), now, Some(id))
                    .map(|node| (node, Some(request)))
            });
            // Local coverage or a transfer may block the approved episode. A
            // different airing still uses its own deadline and normal checks.
            let Some((node, review)) = selected.or_else(|| {
                select_episode(&nodes, &held, &retries, now, only).map(|node| (node, None))
            }) else {
                self.youtube_tv_state(&item.id,"waiting","Remaining episodes have local matches, pending transfers or scheduled retries.").await?;
                continue;
            };
            if self
                .db
                .tv_acquisition_blocked(&item.id, std::slice::from_ref(&node.id))
                .await?
            {
                // Give other airings a turn without searching for a duplicate.
                if review.is_none() {
                    retries.insert(airing(node), now.timestamp() + 300);
                    self.db.set_kv(&key, &json!(retries)).await?;
                }
                self.youtube_tv_state(
                    &item.id,
                    "waiting",
                    "Checking for matching files and transfers under another series entry.",
                )
                .await?;
                continue;
            }
            // Persist a bounded retry window before network I/O so a restart
            // does not spin on an unavailable video or starve older episodes.
            let delay = if node
                .air_or_release_at
                .is_some_and(|d| now - d < chrono::Duration::days(2))
            {
                7200
            } else {
                86400
            };
            if review.is_some()
                && (self.media.is_stream_deferred()
                    || self.media.youtube_matching_pending().await
                    || self.youtube_provider_hold(Utc::now()).await?.is_some())
            {
                return Ok(());
            }
            // A review is bound to the exact old deadline. Advance it once at
            // attempt start so an early return or restart cannot replay it.
            let review_floor = review
                .as_ref()
                .map_or(0, |r| r.retry_at().saturating_add(1));
            retries.insert(airing(node), (now.timestamp() + delay).max(review_floor));
            self.db.set_kv(&key, &json!(retries)).await?;
            self.youtube_tv_state(
                &item.id,
                "searching",
                "Searching official channels for a released episode.",
            )
            .await?;
            match self.try_youtube_episode(&item,node,&allowed,auto.as_ref(),scoped.is_some(),review).await {
                Ok(true) => self.youtube_tv_state(&item.id,"ready","Episode imported. Monitoring for missing and new episodes.").await?,
                Ok(false) => self.youtube_tv_state(&item.id,"waiting","No unique official match for the last episode. Other episodes will still be checked.").await?,
                Err(err) => {
                    let (delay,provider_delay,message)=retry_policy(&err.to_string());
                    let failed_at=Utc::now().timestamp();
                    let until=(failed_at+delay).max(review_floor);
                    retries.insert(airing(node),until);
                    if let Some(pause)=provider_delay {
                        self.db.set_kv(COOLDOWN,&json!({"state":"waiting","message":message,"retry_at":failed_at+pause})).await?;
                    }
                    self.db.set_kv(&key,&json!(retries)).await?;
                    warn!(item_id=%item.id,node_id=%node.id,reason=message,retry_at=until,"YouTube TV acquisition deferred");
                    self.youtube_tv_state(&item.id,"error",message).await?;
                }
            }
            break;
        }
        Ok(())
    }

    /// A manual request and an automatic search can both wait for a download
    /// slot. Re-read local coverage under the item lock before starting either.
    pub(super) async fn check_youtube_episode_coverage(
        &self,
        item_id: &str,
        node_id: Option<&str>,
        automatic: bool,
    ) -> Result<()> {
        self.gate(ModuleId::MediaFeeds)?;
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("youtube_tv_download")
            .await?;
        let held = || {
            MonarrError::Policy(
                "Select a missing, monitored TV episode without a local match.".into(),
            )
        };
        let node_id = node_id.ok_or_else(held)?;
        let item = self.db.get_catalog_item(item_id).await?.ok_or_else(held)?;
        if item.kind != MediaKind::Tv
            || (automatic
                && (!enabled(&self.media.media_cfg(), &item)
                    || ((self.media.is_stream_deferred()
                        || self.media.youtube_matching_pending().await)
                        && !self.completed_match(item_id, node_id))))
        {
            return Err(held());
        }
        let nodes = self.db.list_catalog_nodes(item_id).await?;
        let local = self.media.youtube_local_coverage(&item, &nodes).await?;
        if select_episode(&nodes, &local, &Retries::new(), Utc::now(), Some(node_id)).is_none() {
            return Err(held());
        }
        Ok(())
    }

    async fn check_automatic_coverage(&self, item: &str, node: &str, scoped: bool) -> Result<()> {
        let allowed = if scoped {
            self.completed_request()
                .is_some_and(|r| r.automatic && r.matched && r.item == item && r.node == node)
        } else {
            !self.media.is_stream_deferred()
        };
        if !self.media.media_cfg().youtube_tv_auto_link || !allowed {
            return Err(MonarrError::Policy(
                "Automatic YouTube linking is paused.".into(),
            ));
        }
        self.check_youtube_episode_coverage(item, Some(node), true)
            .await
    }

    async fn try_youtube_episode(
        &self,
        item: &CatalogItem,
        node: &CatalogNode,
        allowed: &[String],
        auto: Option<&AutomaticLink>,
        scoped: bool,
        review: Option<SpeechReview>,
    ) -> Result<bool> {
        if scoped
            && !self.completed_request().is_some_and(|r| {
                r.matched && r.automatic == auto.is_some() && r.item == item.id && r.node == node.id
            })
        {
            return Ok(false);
        }
        let localized = if let Some(link) = auto.filter(|a| localized::english_dub(a, node)) {
            let Some(release) = self.localized_episode(item, node, link).await? else {
                return Ok(false);
            };
            Some(release)
        } else {
            None
        };
        let reviewed = if auto.is_none() && !node.domain_meta["edition_upload"].is_null() {
            let Some(url) = self.reviewed_premiere(item, node, allowed).await? else {
                return Ok(false);
            };
            Some(url)
        } else {
            None
        };
        let results = if localized.is_some() || reviewed.is_some() {
            Vec::new()
        } else if let Some(link) = auto {
            self.youtube
                .search_automatic_episode(item, link, &node.title)
                .await?
        } else {
            let query = episode_query(&item.title, &node.title);
            self.youtube
                .search_youtube_candidates(item, &query, 10)
                .await?
        };
        let mut found = reviewed.or_else(|| localized.as_ref().map(|release| release.url.clone()));
        let mut checked = HashSet::new();
        for r in results {
            let (Some(url), Some(channel), Some(title)) = (
                r["webpage_url"].as_str(),
                r["channel_id"].as_str(),
                r["title"].as_str(),
            ) else {
                continue;
            };
            if !allowed.iter().any(|c| c == channel) {
                continue;
            }
            let Some(listed) = listed_episode(&item.title, node, title) else {
                continue;
            };
            let (url, video) = validate_wanted_youtube_url(url)?;
            if r["video_id"] != video || !checked.insert(video.clone()) {
                continue;
            }
            if checked.len() > 3 {
                return Ok(false);
            }
            let (owner, actual, date, seconds) = self.youtube.episode_video_details(&video).await?;
            if owner != channel
                || !upload_matches(&item.title, node, listed, &actual, &date, seconds)
            {
                continue;
            }
            // A title-compatible re-upload on a different date must not
            // shadow the matching original. A held matching upload fences it.
            if self.youtube.youtube_video_held(&video).await? || found.replace(url).is_some() {
                return Ok(false);
            }
        }
        let Some(url) = found else { return Ok(false) };
        // Re-resolve all mutable state after remote search, under the same
        // per-item dispatch lock as TV automation.
        if (scoped && !self.completed_match(&item.id, &node.id))
            || (!scoped && self.media.youtube_matching_pending().await)
        {
            return Ok(false);
        }
        let _lock = self.media.lock_item_dispatch(&item.id).await;
        self.gate(ModuleId::MediaFeeds)?;
        self.gate(ModuleId::MediaTv)?;
        self.ensure_tv_mutations_allowed("youtube_tv_download")
            .await?;
        let Some(fresh) = self.db.get_catalog_item(&item.id).await? else {
            return Ok(false);
        };
        if self.core_cancel.is_cancelled()
            || !enabled(&self.media.media_cfg(), &fresh)
            || fresh.root_path != item.root_path
            || fresh.updated_at != item.updated_at
        {
            return Ok(false);
        }
        let completed =
            (scoped && self.completed_match(&fresh.id, &node.id)).then_some(fresh.id.as_str());
        let Some(mut held) = self
            .media
            .youtube_tv_reservations(&fresh, completed)
            .await?
        else {
            return Ok(false);
        };
        let nodes = self.db.list_catalog_nodes(&item.id).await?;
        held.extend(self.media.youtube_local_coverage(&fresh, &nodes).await?);
        let Some(target) = nodes.iter().find(|n| n.id == node.id) else {
            return Ok(false);
        };
        if target.updated_at != node.updated_at
            || target.domain_meta["edition_upload"] != node.domain_meta["edition_upload"]
            || target.domain_meta["absolute_episode_number"]
                != node.domain_meta["absolute_episode_number"]
            || target.domain_meta["runtime"] != node.domain_meta["runtime"]
            || airing(target) != airing(node)
            || select_episode(&nodes, &held, &Retries::new(), Utc::now(), Some(&node.id)).is_none()
        {
            return Ok(false);
        }
        if let Some(request) = &review {
            let [channel] = allowed else { return Ok(false) };
            if scoped
                || auto.is_some()
                || fresh.title != item.title
                || fresh.year != item.year
                || fresh.created_at != item.created_at
                || fresh.external_id != item.external_id
                || fresh.metadata_json != item.metadata_json
                || target.title != node.title
                || target.index_number != node.index_number
                || target.secondary_index != node.secondary_index
                || target.parent_node_id != node.parent_node_id
                || target.created_at != node.created_at
                || target.air_or_release_at != node.air_or_release_at
                || self.media.is_stream_deferred()
                || self.media.youtube_matching_pending().await
                || self.youtube_provider_hold(Utc::now()).await?.is_some()
                || official_channels(&fresh, &self.db.list_external_ids(&fresh.id).await?)?
                    != allowed
                || SpeechReview::pending(&fresh, target, channel, request.retry_at()).as_ref()
                    != Some(request)
            {
                return Ok(false);
            }
        }
        self.youtube_tv_state(
            &item.id,
            "downloading",
            "Downloading a verified official episode.",
        )
        .await?;
        self.youtube
            .grab_wanted_with_source_check(
                &item.id,
                Some(&node.id),
                &url,
                true,
                auto.map(|a| (a.channel_id.as_str(), a.language.as_str())),
                review,
                || async {
                    if let Some(release) = &localized {
                        if self.dub_on_disk(&item.id, release).await? {
                            return Err(MonarrError::Policy(
                                "A local copy of this dubbed episode already exists.".into(),
                            ));
                        }
                    }
                    if auto.is_some() {
                        self.check_automatic_coverage(&item.id, &node.id, scoped)
                            .await
                    } else {
                        self.check_youtube_episode_coverage(&item.id, Some(&node.id), true)
                            .await
                    }
                },
            )
            .await?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeDelta;

    fn episode(id: &str, title: &str, day: i64) -> CatalogNode {
        let now = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        CatalogNode {
            id: id.into(),
            catalog_item_id: "show".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(2021),
            secondary_index: Some(1),
            title: title.into(),
            monitored: true,
            air_or_release_at: Some(now + TimeDelta::days(day)),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn speech_review_is_limited_to_one_pinned_airing_and_never_overrides_local_coverage() {
        let mut pinned = episode("pinned", "Premiere", 0);
        pinned.domain_meta = json!({"edition_upload":{"channel_id":"publisher"}});
        let other = episode("another", "Premiere", 0);
        let now = pinned.air_or_release_at.unwrap();
        let nodes = [other, pinned];
        let slot = airing(&nodes[1]);
        let mut retries = Retries::new();
        for (remaining, accepted) in [
            (86400, false),
            (86401, true),
            (604800, true),
            (604801, false),
        ] {
            let at = now.timestamp() + remaining;
            retries.insert(slot.clone(), at);
            assert_eq!(
                speech_deadline(&nodes[1], "publisher", &retries, now.timestamp()),
                accepted.then_some(at)
            );
            assert_eq!(
                speech_deadline(&nodes[1], "other", &retries, now.timestamp()),
                None
            );
            assert_eq!(
                speech_deadline(&nodes[0], "publisher", &retries, now.timestamp()),
                None
            );
        }
        retries.insert(slot, now.timestamp() + 604800);
        assert!(next_episode(&nodes, &HashSet::new(), &retries, now).is_none());
        let exact = |held: &HashSet<String>| {
            select_episode(&nodes, held, &Retries::new(), now, Some("pinned"))
                .map(|node| node.id.as_str())
        };
        assert_eq!(exact(&HashSet::new()), Some("pinned"));
        assert_eq!(exact(&HashSet::from(["another".to_owned()])), None);
    }

    #[test]
    fn speech_upgrade_keeps_other_retries_and_covered_files() {
        let now = 1_700_000_000;
        let mut nodes = Vec::new();
        let mut retries = Retries::new();
        for (title, delay) in [
            ("review", 604500),
            ("private", 86400),
            ("limited", 1800),
            ("future", 700000),
            ("foreign", 604500),
            ("present", 604500),
            ("old", 400000),
        ] {
            let mut n = episode(title, title, 0);
            n.domain_meta = json!({"edition_upload":{"channel_id": if title=="foreign" {"other"}else{"local"}}});
            if title == "present" {
                n.status = NodeStatus::Available;
            }
            retries.insert(airing(&n), now + delay);
            nodes.push(n);
        }
        let mut expected = retries.clone();
        expected.remove(&airing(&nodes[0]));
        backfill::recheck_speech_holds(&nodes, "local", now, &mut retries);
        assert_eq!(retries, expected);
    }

    #[test]
    fn completed_playback_does_not_authorize_another_episode_or_player() {
        let now = Instant::now();
        let mut request = CompletedRequest {
            item: "show".into(),
            node: "episode".into(),
            observed: now,
            issued: now,
            batch: None,
            matched: true,
            automatic: false,
        };
        assert!(request.applies("show", "episode", Some(now)));
        assert!(!request.applies("other", "episode", Some(now)));
        assert!(!request.applies("show", "other", Some(now)));
        assert!(!request.applies("show", "episode", None));
        assert!(!request.applies("show", "episode", Some(now + Duration::from_secs(1))));
        request.issued -= Duration::from_secs(601);
        assert!(!request.applies("show", "episode", Some(now)));
    }

    #[test]
    fn matching_and_existing_claims_win_before_backfill() {
        let now = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let mut nodes = vec![
            episode("old", "A day at the zoo", -2),
            episode("new", "Play in the park", 0),
            episode("copy", "PLAY IN THE PARK!", 0),
            episode("future", "Next time", 1),
        ];
        let mut retries = Retries::new();
        let held = HashSet::from(["new".to_string()]);
        assert_eq!(
            next_episode(&nodes, &held, &retries, now).unwrap().id,
            "old"
        );
        retries.insert(airing(&nodes[0]), now.timestamp() + 60);
        assert!(next_episode(&nodes, &held, &retries, now).is_none());
        assert!(select_episode(&nodes, &held, &retries, now, Some("copy")).is_none());
        // Explicit requests do not inherit the automatic retry schedule,
        // but must still respect a local match under another episode ID.
        assert!(select_episode(&nodes, &held, &Retries::new(), now, Some("copy")).is_none());
        assert_eq!(
            select_episode(&nodes, &held, &Retries::new(), now, Some("old"))
                .unwrap()
                .id,
            "old"
        );
        nodes[1].status = NodeStatus::Downloading;
        assert!(next_episode(&nodes, &HashSet::new(), &retries, now).is_none());
        nodes[1].status = NodeStatus::Wanted;
        assert!(matches!(
            next_episode(&nodes, &HashSet::new(), &retries, now)
                .unwrap()
                .id
                .as_str(),
            "new" | "copy"
        ));
        assert_eq!(
            next_episode(&nodes, &held, &retries, now + TimeDelta::days(1))
                .unwrap()
                .id,
            "future"
        );
    }

    #[test]
    fn monitoring_and_parent_are_required() {
        let now = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let mut nodes = vec![
            episode("season", "Season", -1),
            episode("episode", "Episode", 0),
        ];
        nodes[0].node_kind = CatalogNodeKind::Season;
        nodes[1].parent_node_id = Some("season".into());
        let selected = |rows: &[CatalogNode]| {
            next_episode(rows, &HashSet::new(), &Retries::new(), now).is_some()
        };
        assert!(selected(&nodes));
        nodes[0].monitored = false;
        assert!(!selected(&nodes));
        nodes[0].monitored = true;
        nodes[1].monitored = false;
        assert!(!selected(&nodes));
        nodes[1].monitored = true;
        nodes[1].air_or_release_at = None;
        assert!(!selected(&nodes));
    }

    #[test]
    fn upload_day_tolerance_requires_an_exact_distinctive_title() {
        let matches = |node: &CatalogNode, title: &str, date: &str| {
            upload_matches(
                "Other Series",
                node,
                ListedEpisode::Standard,
                title,
                date,
                420,
            )
        };
        let ep = episode("a", "How to drive a tractor", 0);
        assert!(matches(&ep, &ep.title, "20231115"));
        assert!(matches(
            &ep,
            "How to drive a tractor | Farm school",
            "20231114"
        ));
        assert!(!matches(
            &ep,
            "How to drive a tractor | Farm school",
            "20231115"
        ));
        assert!(!matches(&ep, &ep.title, "20231116"));
        assert!(!matches(&ep, &ep.title, ""));
        assert!(!matches(
            &episode("b", "Penguins", 0),
            "Penguins",
            "20231115"
        ));
    }

    #[test]
    fn russian_premieres_require_the_same_number_day_and_bounded_duration() {
        let series = "Masha and the Bear (RU)";
        let title = "Маша и Медведь 💥 НОВАЯ СЕРИЯ 2026💥 Городские джунгли 📦🤪🏙️ (Серия 172) Masha and the Bear";
        let mut node = episode("a", "Городские джунгли", 0);
        node.air_or_release_at = Some("2026-04-23T00:00:00Z".parse().unwrap());
        node.domain_meta = json!({"runtime":7});
        assert_eq!(
            episode_query(series, &node.title),
            "Masha and the Bear Городские джунгли"
        );
        let matches = |actual: &str, day: &str, duration| {
            let listed = listed_episode(series, &node, title).unwrap();
            upload_matches(series, &node, listed, actual, day, duration)
        };
        assert!(matches(&title.replace("172", "１７２"), "20260423", 839));
        assert!(!matches(&title.replace("172", "173"), "20260423", 839));
        assert!(!matches(title, "20260424", 839));
        for seconds in [0, 180, 1800, 3900] {
            assert!(!matches(title, "20260423", seconds));
        }
        node.domain_meta["absolute_episode_number"] = json!(172);
        assert!(listed_episode(series, &node, title).is_some());
        node.domain_meta["absolute_episode_number"] = json!(171);
        assert!(listed_episode(series, &node, title).is_none());
        node.domain_meta["absolute_episode_number"] = json!("unknown");
        assert!(listed_episode(series, &node, title).is_none());
        assert!(listed_episode("Masha and the Bear", &node, title).is_none());
        assert_eq!(episode_query("Series (ES)", "Otro"), "Series (ES) Otro");
    }

    #[test]
    fn russian_titles_do_not_fall_back_to_a_phrase_inside_a_compilation() {
        let series = "Masha and the Bear (RU)";
        let title = "Маша и Медведь 💥НОВАЯ СЕРИЯ 2026💥 Сказка о потерянном времени 🐻🕰️❌ (Серия 163) Masha and the Bear";
        let mut node = episode("b", "Сказка о потерянном времени", 0);
        node.air_or_release_at = Some("2026-01-15T00:00:00Z".parse().unwrap());
        let listed = listed_episode(series, &node, title).unwrap();
        assert!(upload_matches(
            series, &node, listed, title, "20260115", 420
        ));
        for rejected in [
            title.replace("Сказка", "Другая сказка"),
            title.replace("Серия 163", "Серия 163-165"),
            title.replace("Серия 163", "Серия 163 и Серия 164"),
            title.replace("Серия 163", "Серия 0"),
            title.replace("Серия 163", ""),
            format!("Сборник {title}"),
            format!("ПРЯМОЙ ЭФИР {title}"),
            format!("Тизер {title}"),
            format!("{title} LIVE"),
            format!("{title} и другие серии"),
        ] {
            assert!(
                listed_episode(series, &node, &rejected).is_none(),
                "{rejected}"
            );
        }
        let old = "Маша и Медведь 💥 Как снег на голову (Серия １９４) Masha and the Bear";
        let mut node = episode("c", "Как снег на голову", 0);
        node.domain_meta = json!({"runtime":7, "absolute_episode_number":194});
        let listed = listed_episode(series, &node, old).unwrap();
        assert!(upload_matches(series, &node, listed, old, "20231114", 1628));
    }

    #[test]
    fn titles_reject_promos_and_unrelated_compilations() {
        assert!(title_agrees(
            "The Zoo Song – Animal Song for Kids",
            "The Zoo Song | Animal Song For Kids"
        ));
        assert!(title_agrees(
            "How to drive a tractor",
            "How to drive a tractor! | Farm school"
        ));
        assert!(!title_agrees(
            "How to drive a tractor",
            "How to drive a tractor | TRAILER"
        ));
        assert!(!title_agrees(
            "How to drive a tractor",
            "How to drive a tractor compilation"
        ));
        assert!(!title_agrees("Penguins", "All about penguins and seals"));
        assert!(!title_agrees("123", "123"));
        assert!(title_agrees("#127 - Un titre", "#127 - Translated title"));
        assert!(!title_agrees("#127 - Un titre", "#12 - Translated title"));
    }

    #[test]
    fn retry_time_excludes_published_and_unmonitored_episodes() {
        let now = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        let mut nodes = [
            episode("a", "Published", -5),
            episode("b", "Off", -4),
            episode("c", "Missing", -2),
            episode("d", "Missing again", -1),
        ];
        nodes[0].status = NodeStatus::Available;
        nodes[1].monitored = false;
        for n in &mut nodes {
            n.domain_meta = json!({"edition_upload":{}});
        }
        let mut retries = Retries::new();
        for (n, delay) in nodes.iter().zip([7200, 9000, 500000, 400000]) {
            retries.insert(airing(n), now.timestamp() + delay);
        }
        assert_eq!(
            pending_retry(&nodes, &retries, now),
            Some((now.timestamp() + 400000, 2, true))
        );
        retries.remove(&airing(&nodes[2]));
        assert!(pending_retry(&nodes, &retries, now).is_none());
        nodes[2].status = NodeStatus::Available;
        nodes[3].domain_meta = json!({});
        assert_eq!(
            pending_retry(&nodes, &retries, now),
            Some((now.timestamp() + 400000, 1, false))
        );
    }

    #[test]
    fn older_auth_challenge_waits_without_blocking_the_next_airing() {
        let state = json!({"state":"error","message":LEGACY_AUTH_HOLD,"at":10});
        let mut retries = Retries::from([("A".into(), 3610), ("B".into(), 7200)]);
        previous_auth_retry(
            &mut retries,
            &json!({"state":"error","message":"timeout","at":10}),
            3611,
        );
        assert_eq!(retries["A"], 3610);
        let mut ambiguous = retries.clone();
        ambiguous.insert("C".into(), 3609);
        previous_auth_retry(&mut ambiguous, &state, 3611);
        assert_eq!(ambiguous["A"], 3610);
        previous_auth_retry(&mut retries, &state, 3611);
        assert_eq!(retries["A"], 86410);
        assert_eq!(retries["B"], 7200);
    }

    #[test]
    fn provider_challenges_cool_down_all_shows_but_a_private_video_does_not() {
        let (episode, provider, _) = retry_policy("Sign in to confirm the YouTube session.");
        assert_eq!((episode, provider), (86400, Some(3600)));
        assert_eq!(retry_policy("HTTP Error 429").1, Some(1800));
        assert!(retry_policy("Private video").1.is_none());
        let (delay, global, _) =
            retry_policy("Could not confirm spoken Russian on the episode's audio track.");
        assert_eq!(delay, 7 * 86400);
        assert!(global.is_none());
        assert!(retry_policy("This video is not available").1.is_none());
        assert!(title_agrees("Learn 123", "Learn １２３"));
    }

    #[test]
    fn empty_and_incomplete_catalogs_are_not_current() {
        let now = DateTime::from_timestamp(1_700_000_000, 0).unwrap();
        assert_eq!(episode_status(&[], now).unwrap()["state"], "waiting");
        let mut ep = episode("new", "Pilot", -1);
        assert!(episode_status(&[ep.clone()], now).is_none());
        ep.air_or_release_at = None;
        assert_eq!(
            episode_status(&[ep.clone()], now).unwrap()["state"],
            "waiting"
        );
        ep.monitored = false;
        assert_eq!(episode_status(&[ep], now).unwrap()["state"], "waiting");
    }

    #[test]
    fn monitored_official_downloads_are_opt_in_and_canary_scoped() {
        let mut c = monarr_core::config::MediaConfig {
            tv_automation_enabled: true,
            tv_automation_dry_run: false,
            ..Default::default()
        };
        let mut item = CatalogItem {
            id: "show".into(),
            kind: MediaKind::Tv,
            title: "Series".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: "/library/series".into(),
            status: "wanted".into(),
            metadata_json: json!({"network":"YouTube Premium"}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        assert!(!enabled(&c, &item));
        c.youtube_tv_auto_download = true;
        assert!(enabled(&c, &item));
        c.tv_canary_item_ids = vec!["other".into()];
        assert!(!enabled(&c, &item));
        c.tv_canary_item_ids.clear();
        c.tv_automation_dry_run = true;
        assert!(!enabled(&c, &item));
        c.tv_automation_dry_run = false;
        item.monitored = false;
        assert!(!enabled(&c, &item));
        item.monitored = true;
        item.metadata_json = json!({"network":"Some other broadcaster"});
        assert!(!enabled(&c, &item));
        c.youtube_tv_auto_link = true;
        assert!(enabled(&c, &item));
        assert!(!MediaManager::youtube_series(&item));
        c.tv_canary_item_ids = vec!["another".into()];
        assert!(!enabled(&c, &item));
        c.tv_canary_item_ids.clear();
        c.youtube_tv_auto_download = false;
        assert!(!enabled(&c, &item));
    }
}
