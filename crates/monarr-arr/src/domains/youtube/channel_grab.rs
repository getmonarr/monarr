use super::*;
use std::future::Future;
use youtube_native_extractor::{fetch_channel_uploads_page, ChannelUploadsPage};

/// Persist the discovery source so an explicit backfill survives a worker restart.
pub(super) const UPLOADS_EXTRACTOR: &str = "youtube:uploads";
/// Guard against an upstream cursor loop that returns a fresh token each time.
/// Unlike a normal poll, reaching this bound is an error, never a complete scan.
const MAX_UPLOAD_PAGES: usize = 1_000;

impl YouTubeEngine {
    pub async fn video_channel(&self, video_id: &str) -> Result<Value> {
        let (channel_id, title) =
            youtube_native_extractor::fetch_video_owner(&self.http, video_id).await?;
        Ok(json!({ "channel_id": channel_id, "title": title }))
    }

    pub async fn grab_channel_uploads<F, Fut>(
        &self,
        channel_id: &str,
        title: Option<&str>,
        bucket_id: Option<&str>,
        authorize_commit: F,
    ) -> Result<Value>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        self.grab_upload_pages(
            channel_id,
            title,
            bucket_id,
            authorize_commit,
            |token| async move {
                fetch_channel_uploads_page(&self.http, channel_id, token.as_deref()).await
            },
        )
        .await
    }

    async fn grab_upload_pages<F, Fut, P, Page>(
        &self,
        channel_id: &str,
        title: Option<&str>,
        bucket_id: Option<&str>,
        mut authorize_commit: F,
        mut fetch_page: P,
    ) -> Result<Value>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<()>>,
        P: FnMut(Option<String>) -> Page,
        Page: Future<Output = Result<ChannelUploadsPage>>,
    {
        if !is_valid_channel_id(channel_id) {
            return Err(MonarrError::Parse("invalid YouTube channel ID".into()));
        }

        // Resolve the uploads list before creating a new, paused channel.
        let mut page = fetch_page(None).await?;
        authorize_commit().await?;
        let name = page
            .title
            .as_deref()
            .or(title)
            .map(str::trim)
            .filter(|s| !matches!(*s, "" | "." | "..") && !s.contains(char::is_control))
            .unwrap_or(channel_id);
        // The uploads playlist can omit the channel's avatar. Use an upload
        // thumbnail for new channels without replacing saved subscription art.
        let thumbnail = page.entries.iter().find_map(|(entry, _)| {
            entry
                .thumbnail_url
                .as_deref()
                .filter(|url| url.starts_with("https://"))
        });
        let mut channel = self
            .db
            .ensure_youtube_grab_channel(
                channel_id,
                name,
                bucket_id.map(str::trim).filter(|id| !id.is_empty()),
                thumbnail,
            )
            .await?;
        let cfg = self.cfg.read().await.clone();
        let spec = self.resolve_effective_spec(&cfg, Some(&channel)).await;
        channel.skip_shorts = Some(spec.skip_shorts);

        let library = self.feed_library_ids().await?;
        let mut seen = HashSet::new();
        let mut cursors = HashSet::new();
        let mut queued = 0;
        let mut skipped = 0;
        loop {
            let mut batch = Vec::with_capacity(page.entries.len());
            let mut claims = Vec::new();
            for (entry, duration_secs) in page.entries {
                if !seen.insert(entry.video_id.clone()) {
                    continue;
                }
                if evaluate_channel_filters(&cfg, &channel, &entry, true).is_err()
                    || duration_secs.is_some_and(|d| {
                        spec.min_duration_secs.is_some_and(|min| d < min)
                            || spec.max_duration_secs.is_some_and(|max| d > max)
                    })
                {
                    skipped += 1;
                    continue;
                }
                if library.contains(&entry.video_id) {
                    continue;
                }
                let Some(claim) = self.acquisition_claims.acquire(&entry.video_id, None)? else {
                    continue;
                };
                claims.push(claim);
                batch.push(NewYouTubeVideoInput {
                    video_id: entry.video_id,
                    extractor: UPLOADS_EXTRACTOR.to_string(),
                    title: entry.title,
                    webpage_url: entry.url,
                    description: entry.description,
                    thumbnail_url: entry.thumbnail_url,
                    published_at: entry.published_at,
                    duration_secs,
                    is_short: entry.is_short,
                    quality_label: Some(spec.quality.clone()),
                    ..Default::default()
                });
            }
            // Commit one page at a time. A retry can safely rescan the same IDs
            // even if the worker has already started downloading earlier pages.
            let added = self
                .db
                .queue_youtube_channel_uploads(channel_id, batch)
                .await?;
            drop(claims);
            if added > 0 {
                queued += added;
                self.queue_notify.notify_one();
            }
            let Some(next) = page.continuation else { break };
            if cursors.len() + 1 >= MAX_UPLOAD_PAGES || !cursors.insert(Sha256::digest(&next)) {
                return Err(MonarrError::Network(format!(
                    "YouTube channel scan incomplete after {queued} queued. Pagination stalled or exceeded the page limit."
                )));
            }
            page = fetch_page(Some(next)).await.map_err(|e| {
                MonarrError::Network(format!(
                    "YouTube channel scan incomplete after {queued} queued. Retry to pick up missing uploads. {e}"
                ))
            })?;
            authorize_commit().await?;
        }
        Ok(json!({
            "channel_id": channel_id,
            "entries_seen": seen.len(),
            "queued": queued,
            "skipped": skipped,
            "unchanged": seen.len() - queued - skipped,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::ready;

    const CHANNEL: &str = "UC1234567890123456789012";

    fn upload(n: usize) -> (YouTubeAtomEntry, Option<u32>) {
        let id = format!("v{n:010}");
        (
            YouTubeAtomEntry {
                url: format!("https://www.youtube.com/watch?v={id}"),
                title: format!("Episode {n}"),
                published_at: Some(Utc::now() - ChronoDuration::days(365)),
                thumbnail_url: Some(format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg")),
                video_id: id,
                description: None,
                is_short: false,
            },
            Some(1200),
        )
    }

    #[tokio::test]
    async fn channel_uploads_grab_scans_beyond_poll_limit_and_preserves_filters_on_replay() {
        let db = Database::open_in_memory().unwrap();
        let engine = YouTubeEngine::new(
            FeedsDomainConfig::default(),
            db.clone(),
            EventBus::default(),
        );
        let cutoff = Utc::now();
        db.upsert_manual_youtube_channel(
            CHANNEL,
            "Original",
            None,
            &format!("https://www.youtube.com/channel/{CHANNEL}"),
            None,
            true,
            Some(cutoff),
        )
        .await
        .unwrap();
        engine
            .update_channel(
                CHANNEL,
                YouTubeChannelPatch {
                    title_exclude_regex: Some(Some("Trailer".into())),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let pages = |cursor: Option<String>| {
            let (mut entries, next) = match cursor.as_deref() {
                None => ((0..100).map(upload).collect::<Vec<_>>(), Some("p2")),
                Some("p2") => ((100..200).map(upload).collect(), Some("repeat")),
                Some("repeat") => (vec![upload(100)], Some("oldest")),
                Some("oldest") => ((200..205).map(upload).collect(), None),
                _ => panic!("unexpected cursor"),
            };
            if next.is_none() {
                entries[0].0.is_short = true;
                entries[1].0.title = "Trailer".into();
                entries[2].1 = Some(30);
            }
            ready(Ok(ChannelUploadsPage {
                entries,
                title: Some("Replacement".into()),
                continuation: next.map(str::to_string),
            }))
        };
        let _claim = engine
            .acquisition_claims
            .acquire("v0000000001", None)
            .unwrap()
            .unwrap();
        for expected in [201, 0] {
            let result = engine
                .grab_upload_pages(CHANNEL, None, None, || ready(Ok(())), pages)
                .await
                .unwrap();
            assert_eq!(result["entries_seen"], 205);
            assert_eq!(result["queued"], expected);
            assert_eq!(result["skipped"], 3);
        }
        assert!(db.get_youtube_video("v0000000001").await.unwrap().is_none());
        let video = db.get_youtube_video("v0000000204").await.unwrap().unwrap();
        assert_eq!(video.status, "queued");
        assert_eq!(video.extractor, UPLOADS_EXTRACTOR);
        assert_eq!(video.channel_id.as_deref(), Some(CHANNEL));
        let channel = db.get_youtube_channel(CHANNEL).await.unwrap().unwrap();
        assert_eq!(channel.title, "Original");
        assert!(channel.download_enabled);
        assert_eq!(channel.download_after, Some(cutoff));
    }

    #[tokio::test]
    async fn channel_uploads_grab_reports_partial_scan_and_checks_authorization_each_page() {
        let db = Database::open_in_memory().unwrap();
        let engine = YouTubeEngine::new(
            FeedsDomainConfig::default(),
            db.clone(),
            EventBus::default(),
        );
        let pages = |token: Option<String>| {
            ready(Ok(ChannelUploadsPage {
                entries: vec![upload(usize::from(token.is_some()))],
                continuation: Some("cycle".into()),
                title: Some("Sample channel".into()),
            }))
        };
        let mut checks = 0;
        let result = engine
            .grab_upload_pages(
                CHANNEL,
                None,
                None,
                || {
                    checks += 1;
                    ready(if checks == 1 {
                        Ok(())
                    } else {
                        Err(MonarrError::Policy("revoked".into()))
                    })
                },
                pages,
            )
            .await;
        assert!(matches!(result, Err(MonarrError::Policy(_))));
        assert!(db.get_youtube_video("v0000000001").await.unwrap().is_none());
        let err = engine
            .grab_upload_pages(CHANNEL, None, None, || ready(Ok(())), pages)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("incomplete after 1 queued"));
        let ch = db.get_youtube_channel(CHANNEL).await.unwrap().unwrap();
        assert!(!ch.download_enabled);
        assert_eq!(
            ch.thumbnail_url.as_deref(),
            Some("https://i.ytimg.com/vi/v0000000000/hqdefault.jpg")
        );
        assert_eq!(ch.queued_count, 2);
    }
}
