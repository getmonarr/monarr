//! Find & Add discovers feeds. It must never grant permission to download
//! episodes for a catalog item (that requires official_channels separately).
use super::*;
use discovery::Candidate;

pub(super) fn words(s: &str) -> String {
    s.replace('&', " and ")
        .split(|c: char| !c.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Normalized title at a word boundary. An abbreviated title can select a
/// search result, but cannot establish a channel association.
pub(super) fn title_prefix(title: &str, query: &str) -> bool {
    !query.is_empty()
        && title
            .strip_prefix(query)
            .is_some_and(|rest| rest.starts_with(' '))
}

struct Feed {
    channel: Candidate,
    linked_title: Option<String>,
    thumbnail: Option<String>,
}

impl Feed {
    fn result(self) -> Value {
        let id = &self.channel.id;
        let subtitle = match &self.linked_title {
            Some(title) => format!("Linked to {title} · {id}"),
            None if self.channel.language_name.is_empty() => format!("YouTube · {id}"),
            None => format!("{} · {id}", self.channel.language_name),
        };
        let mut row = result_row(self.resolved(), &subtitle, true);
        self.channel.annotate(&mut row);
        row
    }

    fn resolved(&self) -> ResolvedChannel {
        ResolvedChannel {
            channel_url: format!("https://www.youtube.com/channel/{}", self.channel.id),
            channel_id: self.channel.id.clone(),
            title: self.channel.name.clone(),
            thumbnail_url: self.thumbnail.clone(),
            handle: None,
            fanart_url: None,
            playlist_id: None,
        }
    }
}

fn result_row(channel: ResolvedChannel, subtitle: &str, official: bool) -> Value {
    json!({
        "channel_id": channel.channel_id,
        "title": channel.title,
        "subtitle": subtitle,
        "handle": channel.handle,
        "thumbnail_url": channel.thumbnail_url,
        "overview": Value::Null,
        "channel_url": channel.channel_url,
        "official": official,
    })
}

enum FeedQuery {
    Title,
    Direct(ResolvedChannel),
    Unconfirmed(ResolvedChannel),
    Unknown,
}

impl YouTubeEngine {
    // A subscription, a verified badge, and a matching video title are all
    // insufficient. Start with explicit TV/movie links only. The subscription
    // table can supply display metadata, never the association itself.
    async fn linked_feeds(&self) -> Result<Vec<Feed>> {
        self.db
            .with_conn(|conn| {
                let err = |e: monarr_db::rusqlite::Error| MonarrError::Database(e.to_string());
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT e.value, c.title, NULLIF(y.title, e.value), y.thumbnail_url
                         FROM external_ids e JOIN catalog_items c ON c.id = e.catalog_item_id
                         LEFT JOIN youtube_channels y ON y.channel_id = e.value
                         WHERE e.scheme = 'youtube_channel' AND c.kind IN ('tv', 'movie')
                         ORDER BY c.title, e.value",
                    )
                    .map_err(err)?;
                let rows = stmt
                    .query_map([], |r| {
                        let id: String = r.get(0)?;
                        let title: String = r.get(1)?;
                        Ok(Feed {
                            channel: Candidate::linked(
                                id,
                                r.get::<_, Option<String>>(2)?
                                    .unwrap_or_else(|| title.clone()),
                            ),
                            linked_title: Some(title),
                            thumbnail: r.get(3)?,
                        })
                    })
                    .map_err(err)?;
                rows.collect::<std::result::Result<Vec<_>, _>>()
                    .map_err(err)
            })
            .await
    }

    async fn confirmed_feeds(
        &self,
        q: &str,
        direct_id: Option<&str>,
        language: Option<&str>,
        limit: usize,
        recheck: Option<&str>,
    ) -> Result<Vec<Feed>> {
        let needle = words(q);
        if direct_id.is_none() && needle.is_empty() {
            return Ok(Vec::new());
        }
        let mut seen = HashSet::new();
        let mut feeds = Vec::new();
        let linked = self.linked_feeds().await?;
        let exact = linked.iter().any(|feed| {
            feed.linked_title
                .as_deref()
                .is_some_and(|title| words(title) == needle)
        });
        for feed in linked {
            if is_valid_channel_id(&feed.channel.id)
                && direct_id.map_or_else(
                    || {
                        feed.linked_title.as_deref().is_some_and(|title| {
                            let title = words(title);
                            title == needle || (!exact && title_prefix(&title, &needle))
                        })
                    },
                    |cid| cid == feed.channel.id,
                )
                && seen.insert(feed.channel.id.clone())
            {
                feeds.push(feed);
            }
        }
        // Exact links are authoritative. A partial match to a linked edition
        // must not hide other independently confirmed language editions.
        if !feeds.is_empty()
            && (direct_id.is_some() || exact || recheck.is_some_and(|id| seen.contains(id)))
        {
            return Ok(feeds);
        }
        let discovered = match self
            .discover_feeds(q, direct_id, language, limit, recheck)
            .await
        {
            Ok(rows) => rows,
            Err(MonarrError::Network(_) | MonarrError::Policy(_)) if !feeds.is_empty() => {
                return Ok(feeds)
            }
            Err(e) => return Err(e),
        };
        for mut channel in discovered {
            if seen.insert(channel.id.clone()) {
                feeds.push(Feed {
                    channel,
                    linked_title: None,
                    thumbnail: None,
                });
            } else if let Some(link) = feeds.iter_mut().find(|f| f.channel.id == channel.id) {
                // The linked title stays authoritative, even when a directory
                // lookup for another edition also returns its publisher.
                channel.name = std::mem::take(&mut link.channel.name);
                link.channel = channel;
            }
        }
        Ok(feeds)
    }

    /// An explicit address must resolve to a single ID or fail closed.
    /// Don't use metadata scraped from arbitrary HTML to identify a handle.
    async fn feed_query(&self, q: &str, youtube_all: bool) -> Result<FeedQuery> {
        if is_valid_channel_id(q) {
            return self.resolve_channel_input(q).await.map(FeedQuery::Direct);
        }
        if !q.contains("://") && !q.starts_with('@') && !is_valid_playlist_id(q) {
            return Ok(FeedQuery::Title);
        }
        if q.contains("://") {
            let Ok(url) = url::Url::parse(q) else {
                return Ok(FeedQuery::Unknown);
            };
            if !matches!(url.scheme(), "http" | "https")
                || !matches!(
                    url.host_str(),
                    Some("youtube.com" | "www.youtube.com" | "m.youtube.com" | "youtu.be")
                )
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return Ok(FeedQuery::Unknown);
            }
            if let Some(id) = url
                .path()
                .strip_prefix("/channel/")
                .and_then(|path| path.split('/').next())
                .filter(|id| is_valid_channel_id(id))
            {
                if extract_playlist_id(q).is_none() {
                    return self.resolve_channel_input(id).await.map(FeedQuery::Direct);
                }
            }
        }
        if extract_playlist_id(q).is_some() {
            return if youtube_all {
                self.resolve_channel_input(q).await.map(FeedQuery::Direct)
            } else {
                Ok(FeedQuery::Unknown)
            };
        }
        let url = if q.starts_with('@') {
            format!("https://www.youtube.com/{q}")
        } else {
            q.to_owned()
        };
        match youtube_native_extractor::resolve_channel_innertube(&self.http, &url).await {
            Ok(Some((id, _))) if is_valid_channel_id(&id) => {
                self.resolve_channel_input(&id).await.map(FeedQuery::Direct)
            }
            // Preserve legacy direct lookup in broad mode only. A fallback
            // result cannot be labeled official or used as proof on Add.
            _ if youtube_all => self
                .resolve_channel_input(q)
                .await
                .map(FeedQuery::Unconfirmed),
            Err(e) => Err(e),
            _ => Ok(FeedQuery::Unknown),
        }
    }

    pub async fn search_channels_for_unified(
        &self,
        query: &str,
        limit: usize,
        youtube_all: bool,
        language: Option<&str>,
    ) -> Result<Vec<Value>> {
        let q = query.trim();
        let limit = limit.clamp(1, 10);
        let direct = match self.feed_query(q, youtube_all).await? {
            FeedQuery::Title => None,
            FeedQuery::Direct(d) => Some(d),
            FeedQuery::Unconfirmed(d) => return Ok(vec![result_row(d, "YouTube Channel", false)]),
            FeedQuery::Unknown => return Ok(Vec::new()),
        };
        let confirmed = self.confirmed_feeds(
            q,
            direct.as_ref().map(|d| d.channel_id.as_str()),
            language,
            limit,
            None,
        );
        // Broad search uses YouTube's channel ranking. Even a full page of
        // confirmed editions must not prevent other channels from appearing.
        let (feeds, broad) = if youtube_all && direct.is_none() {
            let (proof, channels) = tokio::join!(
                tokio::time::timeout(Duration::from_secs(4), confirmed),
                youtube_native_extractor::search_channels_innertube_at(
                    &self.http,
                    q,
                    limit,
                    self.discovery_test_base()
                )
            );
            (proof.unwrap_or_else(|_| Ok(Vec::new())), Some(channels?))
        } else {
            (confirmed.await, None)
        };
        let feeds = match feeds {
            Ok(feeds) => feeds,
            // A directory outage must not disable the explicit broad search.
            Err(MonarrError::Network(_) | MonarrError::Policy(_)) if youtube_all => Vec::new(),
            Err(e) => return Err(e),
        };
        let mut rows: Vec<_> = feeds.into_iter().take(limit).map(Feed::result).collect();
        if !youtube_all {
            return Ok(rows);
        }
        if let Some(channel) = direct {
            if rows.is_empty() {
                let subtitle = channel.handle.clone().unwrap_or_else(|| {
                    if channel.playlist_id.is_some() {
                        "YouTube Playlist"
                    } else {
                        "YouTube Channel"
                    }
                    .into()
                });
                rows.push(result_row(channel, &subtitle, false));
            }
            return Ok(rows);
        }
        let mut channels = broad.unwrap_or_default();
        for row in rows {
            if let Some(found) = channels
                .iter_mut()
                .find(|c| c["channel_id"] == row["channel_id"])
            {
                found["official"] = Value::Bool(true);
                found["subtitle"] = row["subtitle"].clone();
                for key in [
                    "language",
                    "language_name",
                    "subscriber_count",
                    "subscriber_text",
                ] {
                    if !row[key].is_null() {
                        found[key] = row[key].clone();
                    }
                }
            } else if channels.len() < limit {
                channels.push(row);
            }
        }
        Ok(channels)
    }

    pub(super) async fn confirm_feed(&self, query: &str, id: &str) -> Result<ResolvedChannel> {
        let q = query.trim();
        let rejected = || {
            MonarrError::Policy(
                "Channel is no longer confirmed for this search. Search again.".into(),
            )
        };
        let direct = match self.feed_query(q, false).await? {
            FeedQuery::Title => None,
            FeedQuery::Direct(d) if d.channel_id == id => Some(id),
            _ => return Err(rejected()),
        };
        self.confirmed_feeds(q, direct, None, 1, Some(id))
            .await?
            .into_iter()
            .find(|feed| feed.channel.id == id)
            .map(|f| f.resolved())
            .ok_or_else(rejected)
    }
}
