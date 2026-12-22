//! A reviewed schedule is data, separate from the publisher allow-list.
//! Recheck the uploader and actual speech for each missing premiere.
use super::*;
use monarr_arr::domains::youtube::is_valid_channel_id;
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReviewedUpload {
    pub season: i32,
    pub episode: i32,
    pub video_id: String,
    pub title: String,
    pub upload_title: String,
    pub duration: u64,
    pub number: Option<u32>,
    pub channel_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScheduleRequest {
    youtube_edition_source: String,
    channel_id: String,
    uploads: Vec<ReviewedUpload>,
    dry_run: bool,
    #[serde(default)]
    youtube_after_completed_playback: bool,
}

fn invalid() -> MonarrError {
    MonarrError::Policy(
        "Expected a single linked edition with unique, reviewed episode uploads.".into(),
    )
}

const SPEECH_REVISION: u64 = 3;

fn schedule_key(id: &str) -> String {
    format!("tv.youtube.edition_schedule.{id}")
}

fn valid_index(channel: &str, rows: &[ReviewedUpload]) -> bool {
    let mut videos = HashSet::new();
    let mut slots = HashSet::new();
    let mut titles = HashSet::new();
    is_valid_channel_id(channel)
        && rows.len() <= 1000
        && rows.iter().all(|r| {
            let label = words(&r.upload_title);
            r.season > 0
                && r.episode > 0
                && r.number != Some(0)
                && !words(&r.title).is_empty()
                && r.title.len() <= 512
                && !r.title.contains(['/', '\\'])
                && !r.title.chars().any(char::is_control)
                && r.upload_title.len() <= 1024
                && !label.is_empty()
                && !label.split_whitespace().any(|w| {
                    matches!(
                        w,
                        "трейлер"
                            | "анонс"
                            | "сборник"
                            | "коллекция"
                            | "подряд"
                            | "тизер"
                            | "марафон"
                            | "стрим"
                            | "trailer"
                            | "teaser"
                            | "preview"
                            | "compilation"
                            | "shorts"
                            | "livestream"
                    )
                })
                && (300..=1800).contains(&r.duration)
                && r.channel_id == channel
                && r.video_id.len() == 11
                && r.video_id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
                && videos.insert(&r.video_id)
                && slots.insert((r.season, r.episode))
                && titles.insert(words(&r.title))
        })
}

// The previous detector used the seven-day delay only for speech failures.
// Only re-evaluate recent speech holds for the reviewed publisher. Search,
// transfer, unavailable-video and provider delays are all at most one day.
// This migration neither changes the source nor touches global cooldowns.
pub(super) fn recheck_speech_holds(
    nodes: &[CatalogNode],
    channel: &str,
    now: i64,
    retries: &mut Retries,
) {
    for n in nodes {
        if n.node_kind != CatalogNodeKind::Episode
            || !n.monitored
            || !matches!(n.status, NodeStatus::Missing | NodeStatus::Wanted)
            || n.domain_meta["edition_upload"]["channel_id"] != channel
        {
            continue;
        }
        let slot = airing(n);
        if retries.get(&slot).is_some_and(|until| {
            let remaining = until.saturating_sub(now);
            remaining > 6 * 86400 && remaining <= 7 * 86400
        }) {
            retries.remove(&slot);
        }
    }
}

impl MonarrRuntime {
    pub(in crate::runtime) async fn setup_edition_schedule(
        &self,
        item: &CatalogItem,
        body: Value,
    ) -> Result<Value> {
        self.gate(ModuleId::MediaFeeds)?;
        self.gate(ModuleId::MediaTv)?;
        let req: ScheduleRequest = serde_json::from_value(body).map_err(|_| invalid())?;
        let channels = official_channels(item, &self.db.list_external_ids(&item.id).await?)?;
        if channels.as_slice() != std::slice::from_ref(&req.channel_id)
            || !valid_index(&req.channel_id, &req.uploads)
        {
            return Err(invalid());
        }
        let _guard = self.media.lock_item_dispatch(&item.id).await;
        let grant = if !req.dry_run && req.youtube_after_completed_playback {
            let observed = self.completed_playback().ok_or_else(invalid)?;
            if self.completed_request().is_some() {
                return Err(invalid());
            }
            Some(CompletedRequest {
                item: item.id.clone(),
                node: String::new(),
                observed,
                issued: Instant::now(),
                matched: false,
                automatic: false,
                batch: Some(req.channel_id.clone()),
            })
        } else {
            if !req.dry_run && self.media.is_stream_deferred() {
                return Err(invalid());
            }
            None
        };
        let mut report = self
            .sync_edition_schedule(
                item,
                &req.youtube_edition_source,
                !req.dry_run,
                &req.uploads,
            )
            .await?;
        if !req.dry_run {
            self.db
                .set_kv(
                    &schedule_key(&item.id),
                    &json!({
                        "source": req.youtube_edition_source, "channel": req.channel_id,
                        "root": item.root_path, "created":item.created_at,
                        "speech_revision":SPEECH_REVISION, "next":Utc::now().timestamp()+3600
                    }),
                )
                .await?;
            // A scanner can hold the scan cursor while taking the item lock.
            drop(_guard);
            self.media.request_youtube_matching().await;
            if let Some(request) = grant {
                let current = self.completed_playback();
                let mut pending = self
                    .youtube_completed_request
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if Some(request.observed) == current
                    && !pending
                        .as_ref()
                        .is_some_and(|r| r.applies(&r.item, &r.node, current))
                {
                    *pending = Some(request);
                    report["scoped_backfill"] = json!(true);
                }
            }
        }
        Ok(report)
    }

    /// An explicit association renews only when both item identities and
    /// the publisher are unchanged. Future rows get the ordinary strict matcher.
    pub(super) async fn refresh_edition(
        &self,
        item: &CatalogItem,
        channels: &[String],
    ) -> Result<bool> {
        if !MediaManager::russian_youtube_edition(&item.title) {
            return Ok(false);
        }
        let key = schedule_key(&item.id);
        let Some(mut binding) = self.db.get_kv(&key).await? else {
            return Ok(false);
        };
        let now = Utc::now().timestamp();
        if channels.len() != 1
            || binding["channel"] != channels[0]
            || binding["root"] != json!(item.root_path)
            || binding["created"] != json!(item.created_at)
        {
            return Ok(false);
        }
        let due = binding["next"].as_i64().is_none_or(|t| t <= now);
        let upgrade =
            binding["speech_revision"].is_null() || binding["speech_revision"].as_u64() == Some(2);
        if !due && !upgrade {
            return Ok(false);
        }
        let _guard = self.media.lock_item_dispatch(&item.id).await;
        if self.media.is_stream_deferred() {
            return Ok(false);
        }
        // Re-read under the item lock so a concurrent source edit wins.
        if self.db.get_kv(&key).await?.as_ref() != Some(&binding) {
            return Ok(false);
        }
        if upgrade {
            let retry_key = format!("{RETRY}{}", item.id);
            let mut retries = self.youtube_retries(&item.id, Utc::now()).await?;
            let old_len = retries.len();
            recheck_speech_holds(
                &self.db.list_catalog_nodes(&item.id).await?,
                &channels[0],
                now,
                &mut retries,
            );
            if retries.len() != old_len {
                self.db.set_kv(&retry_key, &json!(retries)).await?;
            }
            binding["speech_revision"] = json!(SPEECH_REVISION);
            self.db.set_kv(&key, &binding).await?;
        }
        if !due {
            return Ok(false);
        }
        let source = binding["source"].as_str().ok_or_else(invalid)?;
        let result = self.sync_edition_schedule(item, source, true, &[]).await;
        binding["next"] = json!(now + 3600);
        self.db.set_kv(&key, &binding).await?;
        Ok(result?["episodes_inserted"].as_u64().is_some_and(|n| n > 0))
    }

    /// Reconcile all local proofs before any new transfer. This temporary
    /// admission is tied to one player observation and one publisher. Each
    /// transfer must pass its own coverage checks and ten-minute timeout.
    pub(super) async fn prepare_edition_turn(
        &self,
        mut request: CompletedRequest,
    ) -> Result<Option<CompletedRequest>> {
        let Some(channel) = request.batch.as_ref() else {
            return Ok(Some(request));
        };
        let Some(item) = self.db.get_catalog_item(&request.item).await? else {
            return Ok(None);
        };
        if !enabled(&self.media.media_cfg(), &item)
            || !MediaManager::russian_youtube_edition(&item.title)
            || official_channels(&item, &self.db.list_external_ids(&item.id).await?)?.as_slice()
                != std::slice::from_ref(channel)
            || self.completed_playback() != Some(request.observed)
        {
            return Ok(None);
        }
        if !request.matched && !self.media.reconcile_youtube_edition(&request.item).await? {
            return Ok(None);
        }
        let now = Utc::now();
        let nodes = self.db.list_catalog_nodes(&request.item).await?;
        let retries = self.youtube_retries(&item.id, now).await?;
        let held = self.media.youtube_local_coverage(&item, &nodes).await?;
        let next = select_episode(&nodes, &held, &retries, now, None);
        let observed = self.completed_playback();
        let mut pending = self
            .youtube_completed_request
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if observed != Some(request.observed) || pending.as_ref() != Some(&request) {
            return Ok(None);
        }
        let Some(node) = next else {
            *pending = None;
            return Ok(None);
        };
        request.issued = Instant::now();
        request.node.clone_from(&node.id);
        request.matched = true;
        *pending = Some(request.clone());
        Ok(Some(request))
    }

    pub(super) async fn reviewed_premiere(
        &self,
        item: &CatalogItem,
        node: &CatalogNode,
        allowed: &[String],
    ) -> Result<Option<String>> {
        let review: ReviewedUpload =
            serde_json::from_value(node.domain_meta["edition_upload"].clone())
                .map_err(|_| invalid())?;
        if !MediaManager::russian_youtube_edition(&item.title)
            || !MediaManager::youtube_series(item)
            || allowed != std::slice::from_ref(&review.channel_id)
            || !valid_index(&review.channel_id, std::slice::from_ref(&review))
            || review.title != node.title
            || Some(review.season) != node.index_number
            || Some(review.episode) != node.secondary_index
            || json!(review.number) != node.domain_meta["absolute_episode_number"]
            || self.youtube.youtube_video_held(&review.video_id).await?
        {
            return Ok(None);
        }
        let (owner, title, _, duration) =
            self.youtube.episode_video_details(&review.video_id).await?;
        if owner != review.channel_id
            || words(&title) != words(&review.upload_title)
            || duration.abs_diff(review.duration) > 3
        {
            return Ok(None);
        }
        Ok(Some(format!(
            "https://www.youtube.com/watch?v={}",
            review.video_id
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn edition_index_rejects_duplicate_ownership_and_trailers() {
        let channel = "UCaaaaaaaaaaaaaaaaaaaaaa";
        let mut a = ReviewedUpload {
            season: 1,
            episode: 1,
            video_id: "abcdefghijk".into(),
            title: "Привет!".into(),
            upload_title: "Мультфильм Привет! серия 1".into(),
            duration: 420,
            number: Some(1),
            channel_id: channel.into(),
        };
        let mut b = a.clone();
        b.episode = 2;
        b.title = "Зима".into();
        assert!(!valid_index(channel, &[a.clone(), b.clone()]));
        b.video_id = "23456789012".into();
        b.upload_title = "Мультфильм Зима серия 2".into();
        assert!(valid_index(channel, &[a.clone(), b]));
        a.upload_title.push_str(" (Трейлер)");
        assert!(!valid_index(channel, &[a]));
    }
}
