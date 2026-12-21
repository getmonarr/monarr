//! On-demand channel discovery. A series lookup is keyed by catalog identity,
//! never by search terms. Find & Add has its own namespace and cannot authorize
//! a catalog download. Automatic evidence stays out of manual external IDs.
use super::feed_search::{title_prefix, words};
use super::*;
use identity::{split_locale, Identity};
use monarr_core::ExternalIdRef;
use monarr_kernel::LruCache;
use youtube_native_extractor::VerifiedChannel;

pub(super) mod automatic;
mod corroboration;
pub(super) mod identity;
mod tvdb;
mod wikidata;

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
enum Lookup {
    Series(Identity),
    Title(String),
    Channel(String),
}

#[derive(Clone, Debug, Eq, PartialEq, Default)]
pub(super) struct Candidate {
    pub id: String,
    pub name: String,
    label: String,
    pub lang: String,
    pub language_name: String,
    original: bool,
    subscriber_count: Option<u64>,
    subscriber_text: Option<String>,
}

impl Candidate {
    pub(super) fn linked(id: String, name: String) -> Self {
        Self {
            id,
            name,
            ..Self::default()
        }
    }

    // Only presentation data may be shared between results for the same ID.
    // None of these fields establishes an association with a catalog item.
    pub(super) fn annotate(&self, row: &mut Value) {
        if !self.lang.is_empty() {
            row["language"] = json!(self.lang);
        }
        if !self.language_name.is_empty() {
            row["language_name"] = json!(self.language_name);
        }
        if let Some(count) = self.subscriber_count {
            row["subscriber_count"] = json!(count);
            row["subscriber_text"] = json!(self.subscriber_text);
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Mode {
    Cached,
    Search,
    Recheck,
}

struct Cache<K, V>(Mutex<LruCache<K, (Instant, V)>>);
impl<K: Eq + std::hash::Hash + Clone, V: Clone> Cache<K, V> {
    fn new() -> Self {
        Self(Mutex::new(LruCache::new(256)))
    }

    fn get(&self, key: &K, mode: Mode) -> Option<V> {
        let mut values = self.0.lock().unwrap_or_else(|e| e.into_inner());
        // A rejected recheck must not leave the previous proof on display.
        if mode == Mode::Recheck {
            values.remove(key);
            return None;
        }
        values
            .get(key)
            .filter(|(until, _)| *until > Instant::now())
            .map(|(_, v)| v.clone())
    }

    fn store(&self, key: K, value: V, found: bool) {
        let ttl = Duration::from_secs(if found { 3600 } else { 300 });
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, (Instant::now() + ttl, value));
    }
}

pub(super) struct Discovery {
    directory: Cache<Lookup, Vec<Candidate>>,
    verified: Cache<String, Option<VerifiedChannel>>,
    permits: Semaphore,
    cooldown: Mutex<Option<Instant>>,
}

impl Default for Discovery {
    fn default() -> Self {
        Self {
            directory: Cache::new(),
            verified: Cache::new(),
            permits: Semaphore::new(3),
            cooldown: Mutex::new(None),
        }
    }
}

fn conflict() -> MonarrError {
    MonarrError::Policy(
        "Conflicting channel or series identities. Check the title or link its channel manually."
            .into(),
    )
}

fn channel_name(name: &str) -> String {
    let text = words(name);
    for suffix in [
        " official youtube channel",
        " official channel",
        " official",
    ] {
        if let Some(base) = text.strip_suffix(suffix) {
            return base.to_owned();
        }
    }
    text
}

fn edition(mut rows: Vec<Candidate>, title: &str) -> Option<Candidate> {
    let (name, lang) = split_locale(title);
    if let Some(lang) = lang {
        rows.retain(|c| c.lang == lang);
    } else if rows.len() > 1
        || rows
            .first()
            .is_some_and(|c| !c.lang.is_empty() && !c.name.is_empty())
    {
        // A partial directory can contain only a different language edition.
        let title = words(name);
        rows.retain(|c| !c.name.is_empty() && channel_name(&c.name) == title);
    }
    // A language can have multiple regional editions. Never break a tie by
    // taking the most popular channel or the first statement in a response.
    (rows.len() == 1).then(|| rows.remove(0))
}

impl YouTubeEngine {
    pub(super) fn discovery_test_base(&self) -> Option<&str> {
        #[cfg(test)]
        return self.test_innertube_base.as_deref();
        #[cfg(not(test))]
        None
    }

    async fn attributions(&self, key: Lookup, mode: Mode) -> Result<Vec<Candidate>> {
        if let Some(rows) = self.discovery.directory.get(&key, mode) {
            return Ok(rows);
        }
        if mode == Mode::Cached {
            return Ok(Vec::new());
        }
        let _permit = self
            .discovery
            .permits
            .acquire()
            .await
            .expect("discovery pool is never closed");
        let mut rows = wikidata::candidates(self, &key).await?;
        if let Lookup::Series(ids) = &key {
            if let Some(tvdb_id) = ids.get("P4835").filter(|_| rows.is_empty()) {
                if let Some(id) = tvdb::channel(self, tvdb_id).await? {
                    rows.push(Candidate {
                        id,
                        ..Default::default()
                    });
                }
            }
        }
        self.discovery
            .directory
            .store(key, rows.clone(), !rows.is_empty());
        Ok(rows)
    }

    async fn confirm_publisher(
        &self,
        mut candidate: Candidate,
        mode: Mode,
    ) -> Result<Option<Candidate>> {
        let cached = self.discovery.verified.get(&candidate.id, mode);
        let channel = match (mode, cached) {
            (Mode::Cached, found) => found.flatten(),
            (Mode::Search, Some(found)) => found,
            _ => {
                let _permit = self
                    .discovery
                    .permits
                    .acquire()
                    .await
                    .expect("discovery pool is never closed");
                let channel = tokio::time::timeout(
                    Duration::from_secs(4),
                    youtube_native_extractor::verified_channel(
                        &self.http,
                        &candidate.id,
                        self.discovery_test_base(),
                    ),
                )
                .await
                .map_err(|_| {
                    MonarrError::Network("YouTube channel verification timed out.".into())
                })??;
                self.discovery.verified.store(
                    candidate.id.clone(),
                    channel.clone(),
                    channel.is_some(),
                );
                channel
            }
        };
        let Some(channel) = channel else {
            return Ok(None);
        };
        // A different verified publisher is still a mismatch. TVDB's direct
        // reference identifies a channel, but does not supply a publisher name.
        let expected = if candidate.name.is_empty() {
            &candidate.label
        } else {
            &candidate.name
        };
        if !expected.is_empty() && channel_name(&channel.title) != channel_name(expected) {
            return Ok(None);
        }
        candidate.name = channel.title;
        candidate.subscriber_count = channel.subscriber_count;
        candidate.subscriber_text = channel.subscriber_text;
        Ok(Some(candidate))
    }

    pub(super) async fn discover_series(
        &self,
        item: &CatalogItem,
        ids: &[ExternalIdRef],
        mode: Mode,
    ) -> Result<Option<Candidate>> {
        let Some((identity, sibling)) = self.series_identity(item, ids).await? else {
            return Ok(None);
        };
        let rows = self.attributions(Lookup::Series(identity), mode).await?;
        // A borrowed identity needs a matching base title in the directory
        // and a positively identified localized edition.
        if sibling.is_some() {
            let expected = words(split_locale(&item.title).0);
            if !rows.iter().any(|row| words(&row.label) == expected) {
                return Ok(None);
            }
        }
        let Some(candidate) = edition(rows, &item.title) else {
            return Ok(None);
        };
        if sibling.is_some() && candidate.name.is_empty() {
            return Ok(None);
        }
        self.confirm_publisher(candidate, mode).await
    }

    /// Title details use cached proof only. Opening a drawer must not initiate
    /// a provider search, create a subscription, or promote a discovery to a link.
    pub async fn cached_youtube_channel(
        &self,
        item: &CatalogItem,
        ids: &[ExternalIdRef],
    ) -> Option<String> {
        self.cached_youtube_channel_details(item, ids).await?["channel_id"]
            .as_str()
            .map(str::to_owned)
    }

    pub async fn cached_youtube_channel_details(
        &self,
        item: &CatalogItem,
        ids: &[ExternalIdRef],
    ) -> Option<Value> {
        if ids
            .iter()
            .any(|id| id.scheme == monarr_core::ExternalIdScheme::YouTubeChannel)
        {
            return None;
        }
        let channel = self.discover_series(item, ids, Mode::Cached).await.ok()??;
        let mut row = json!({"channel_id":channel.id,"title":channel.name});
        channel.annotate(&mut row);
        Some(row)
    }

    pub(super) async fn discover_feeds(
        &self,
        query: &str,
        direct: Option<&str>,
        language: Option<&str>,
        limit: usize,
        recheck: Option<&str>,
    ) -> Result<Vec<Candidate>> {
        // Keep an explicit edition separate from the browser's preferred
        // language. The same constraint applies when Add rechecks the ID.
        // Typed searches are case insensitive. Keep catalog filenames strict.
        let typed = query.to_ascii_uppercase();
        let (base, edition) = split_locale(&typed);
        let needle = words(if edition.is_some() { base } else { query });
        let key = if let Some(id) = direct {
            if !is_valid_channel_id(id) {
                return Ok(Vec::new());
            }
            Lookup::Channel(id.to_owned())
        } else {
            if needle.is_empty() || needle.len() > 200 {
                return Ok(Vec::new());
            }
            Lookup::Title(needle.clone())
        };
        let mode = if recheck.is_some() {
            Mode::Recheck
        } else {
            Mode::Search
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(7);
        let mut rows = self.attributions(key, mode).await?;
        rows.retain(|c| {
            recheck.is_none_or(|id| c.id == id)
                && edition.as_deref().is_none_or(|lang| c.lang == lang)
        });
        rows.sort_by_key(|c| {
            let name = channel_name(&c.name);
            let label = words(&c.label);
            let exact = name == needle;
            let localized = (exact || title_prefix(&name, &needle))
                && label != needle
                && !title_prefix(&label, &needle);
            (
                // A localized channel name is a stronger hint than the UI locale.
                !localized,
                !language.is_some_and(|lang| c.lang.eq_ignore_ascii_case(lang)),
                !exact,
                !c.original,
                c.lang != "en",
                c.lang.clone(),
                c.id.clone(),
            )
        });
        // Bound per-query fanout. Dropping the search cancels pending requests.
        let mut checks = tokio::task::JoinSet::new();
        for (index, candidate) in rows.into_iter().take(limit.min(8)).enumerate() {
            let engine = self.clone();
            checks.spawn(async move { (index, engine.confirm_publisher(candidate, mode).await) });
        }
        let mut verified = Vec::new();
        let mut error = None;
        // Return completed confirmations before the unified source timeout.
        while !checks.is_empty() {
            let result = match tokio::time::timeout_at(deadline, checks.join_next()).await {
                Ok(Some(result)) => result,
                Ok(None) => break,
                Err(_) => {
                    error = Some(MonarrError::Network(
                        "Channel verification timed out.".into(),
                    ));
                    break;
                }
            };
            let (index, checked) = result
                .map_err(|_| MonarrError::Internal("YouTube verification interrupted.".into()))?;
            match checked {
                Ok(Some(row)) => verified.push((index, row)),
                Ok(None) => {}
                Err(e) => error = Some(e),
            }
        }
        if verified.is_empty() {
            if let Some(e) = error {
                return Err(e);
            }
        }
        verified.sort_by_key(|(index, _)| *index);
        Ok(verified.into_iter().map(|(_, row)| row).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edition_requires_unambiguous_locale_or_exact_localized_title() {
        let channel = |name: &str, lang: &str| Candidate {
            name: name.into(),
            lang: lang.into(),
            ..Default::default()
        };
        let choices = vec![
            channel("Example - Official Channel", "en"),
            channel("Exemple", "fr"),
        ];
        assert_eq!(edition(choices.clone(), "Example").unwrap().lang, "en");
        assert!(edition(vec![channel("Exemple", "fr")], "Example").is_none());
        let remakes = vec![channel("Example", "en"), channel("Приклад", "uk")];
        assert_eq!(edition(remakes, "Example (UK)").unwrap().lang, "en");
        assert_eq!(edition(choices.clone(), "Example (FR)").unwrap().lang, "fr");
        assert!(edition(choices.clone(), "Example (DE)").is_none());
        assert!(edition(choices, "An Example").is_none());
        assert!(edition(vec![channel("Example", "")], "Example (FR)").is_none());
        assert!(edition(
            vec![channel("One", "zh"), channel("Two", "zh")],
            "Example (ZH)"
        )
        .is_none());
    }
}
