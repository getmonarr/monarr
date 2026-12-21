#[allow(unused_imports)]
use super::*;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const UNIFIED_SOURCE_TIMEOUT: Duration = Duration::from_secs(8);
#[cfg(all(feature = "media-feeds", feature = "media-library"))]
const INTERACTIVE_YOUTUBE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_ITUNES_BODY_BYTES: usize = 512 * 1024;

#[cfg(feature = "media-feeds")]
fn parse_http_url(raw: &str, field: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(MonarrError::Parse(format!("{field} cannot be empty")));
    }
    let parsed = url::Url::parse(trimmed)
        .map_err(|e| MonarrError::Parse(format!("invalid {field}: {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(MonarrError::Parse(format!(
            "{field} must use http:// or https://"
        )));
    }
    Ok(trimmed.to_string())
}

#[cfg(any(feature = "media-tv", feature = "media-movies"))]
fn search_metadata(kind: MediaKind, row: &Value) -> Result<(Option<String>, AddItemMetadataHints)> {
    let mut hints: AddItemMetadataHints = serde_json::from_value(row.clone())
        .map_err(|e| MonarrError::Parse(format!("invalid search metadata: {e}")))?;
    if [hints.tvdb_id, hints.tmdb_id, hints.tvmaze_id].contains(&Some(0))
        || (kind == MediaKind::Movie && (hints.tvdb_id.is_some() || hints.tvmaze_id.is_some()))
    {
        return Err(MonarrError::Parse(
            "invalid provider ID for media kind".into(),
        ));
    }
    let raw = match row.get("external_id") {
        Some(Value::String(s)) => s.trim().to_ascii_lowercase(),
        Some(Value::Number(n)) if n.is_u64() => n.to_string(),
        Some(Value::Null) | None => String::new(),
        _ => return Err(MonarrError::Parse("invalid external_id".into())),
    };
    if !raw.is_empty() {
        // The existing UI forwards only external_id. Older results used bare
        // numbers, prioritizing TVDB for TV shows and TMDB for movies.
        let (provider, value) = raw.split_once(':').unwrap_or_else(|| {
            let n = raw.parse::<u64>().ok();
            let provider = if raw.starts_with("tt") {
                "imdb"
            } else if n.is_some() && hints.tmdb_id == n {
                "tmdb"
            } else if n.is_some() && hints.tvmaze_id == n {
                "tvmaze"
            } else if kind == MediaKind::Movie {
                "tmdb"
            } else {
                "tvdb"
            };
            (provider, raw.as_str())
        });
        let invalid = || MonarrError::Parse("invalid or conflicting external_id".into());
        if provider == "imdb" {
            if !value
                .strip_prefix("tt")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                || hints
                    .imdb_id
                    .as_deref()
                    .is_some_and(|id| !id.eq_ignore_ascii_case(value))
            {
                return Err(invalid());
            }
            hints.imdb_id = Some(value.to_owned());
        } else {
            let field = match provider {
                "tmdb" => &mut hints.tmdb_id,
                "tvdb" if kind == MediaKind::Tv => &mut hints.tvdb_id,
                "tvmaze" if kind == MediaKind::Tv => &mut hints.tvmaze_id,
                _ => return Err(invalid()),
            };
            let id = value
                .parse::<u64>()
                .ok()
                .filter(|n| *n > 0)
                .ok_or_else(invalid)?;
            if field.is_some_and(|old| old != id) {
                return Err(invalid());
            }
            *field = Some(id);
        }
    }
    let external = hints
        .tvdb_id
        .map(|id| format!("tvdb:{id}"))
        .or_else(|| hints.tmdb_id.map(|id| format!("tmdb:{id}")))
        .or_else(|| hints.tvmaze_id.map(|id| format!("tvmaze:{id}")))
        .or_else(|| hints.imdb_id.as_ref().map(|id| format!("imdb:{id}")));
    Ok((external, hints))
}

impl MonarrRuntime {
    pub(super) async fn validate_root_path_in_media_roots(
        &self,
        raw_root: &str,
        kind: Option<MediaKind>,
    ) -> Result<PathBuf> {
        monarr_db::validate_safe_root_path(raw_root)?;
        let candidate = PathBuf::from(raw_root);
        let cfg = self.config.read().await;
        let mut allowed: Vec<PathBuf> = cfg.storage.media_roots.clone();
        match kind {
            Some(MediaKind::Tv) => allowed.push(cfg.media.tv_root.clone()),
            Some(MediaKind::Movie) => allowed.push(cfg.media.movie_root.clone()),
            Some(MediaKind::Music) => allowed.push(cfg.media.music_root.clone()),
            Some(MediaKind::Book | MediaKind::Audiobook) => {
                allowed.push(cfg.media.book_root.clone())
            }
            Some(MediaKind::ChannelFeed) => allowed.push(cfg.arr.feeds.root_path.clone()),
            _ => {
                allowed.push(cfg.media.tv_root.clone());
                allowed.push(cfg.media.movie_root.clone());
                allowed.push(cfg.media.music_root.clone());
                allowed.push(cfg.media.book_root.clone());
                allowed.push(cfg.arr.feeds.root_path.clone());
                allowed.extend(cfg.media.discovery_roots.iter().cloned());
            }
        }
        drop(cfg);
        if allowed.is_empty() {
            return Err(MonarrError::Policy(
                "no configured media roots available to confine root_path".into(),
            ));
        }
        // Canonicalize the nearest existing ancestor so new subdirectories under an allowed
        // media root work while symlinks escaping the root are rejected fail-closed.
        let mut ancestor = candidate.as_path();
        let mut tail = Vec::new();
        while !ancestor.exists() {
            let Some(name) = ancestor.file_name() else {
                break;
            };
            tail.push(name.to_os_string());
            let Some(parent) = ancestor.parent() else {
                break;
            };
            ancestor = parent;
        }
        let mut resolved =
            std::fs::canonicalize(ancestor).unwrap_or_else(|_| ancestor.to_path_buf());
        for part in tail.into_iter().rev() {
            resolved.push(part);
        }
        let contained = allowed.iter().any(|root| {
            let r = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
            resolved.starts_with(&r)
        });
        if !contained {
            return Err(MonarrError::Policy(format!(
                "root_path '{}' is outside configured media roots",
                candidate.display()
            )));
        }
        Ok(candidate)
    }

    pub(super) async fn cp_list_buckets(&self) -> Result<Value> {
        let buckets = self.db.list_library_buckets().await?;
        Ok(json!({ "buckets": buckets }))
    }

    pub(super) async fn cp_create_bucket(&self, req: Value) -> Result<Value> {
        self.ensure_mutations_allowed("create_bucket").await?;
        let name = req
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let color = req
            .get("color")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("sky");
        let icon = req
            .get("icon")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("folder");
        let default_root_path = req
            .get("default_root_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let default_quality_profile = req
            .get("default_quality_profile")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let sort_order = req.get("sort_order").and_then(Value::as_i64).unwrap_or(0);

        monarr_db::validate_bucket_fields(Some(name), Some(color), default_root_path.as_deref())?;
        if let Some(ref rp) = default_root_path {
            self.validate_root_path_in_media_roots(rp, None).await?;
        }

        let input = monarr_db::NewLibraryBucketInput {
            id: monarr_db::slugify_bucket_id(name),
            name: name.to_string(),
            color: color.to_string(),
            icon: icon.to_string(),
            default_root_path,
            default_quality_profile,
            sort_order,
        };
        let row = self.db.create_library_bucket(&input).await?;
        serde_json::to_value(row).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub(super) async fn cp_update_bucket(&self, id: &str, req: Value) -> Result<Value> {
        self.ensure_mutations_allowed("update_bucket").await?;
        let obj = req
            .as_object()
            .ok_or_else(|| MonarrError::Parse("bucket patch must be a JSON object".into()))?;
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string());
        let color = obj
            .get("color")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string());
        let icon = obj
            .get("icon")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let default_root_path = if obj.contains_key("default_root_path") {
            Some(
                obj.get("default_root_path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned),
            )
        } else {
            None
        };
        let default_quality_profile = if obj.contains_key("default_quality_profile") {
            Some(
                obj.get("default_quality_profile")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned),
            )
        } else {
            None
        };
        let sort_order = obj.get("sort_order").and_then(Value::as_i64);

        monarr_db::validate_bucket_fields(
            name.as_deref(),
            color.as_deref(),
            default_root_path.as_ref().and_then(|o| o.as_deref()),
        )?;
        if let Some(Some(ref rp)) = default_root_path {
            self.validate_root_path_in_media_roots(rp, None).await?;
        }

        let patch = monarr_db::LibraryBucketPatch {
            name,
            color,
            icon,
            default_root_path,
            default_quality_profile,
            sort_order,
        };
        let updated = self
            .db
            .update_library_bucket(id, &patch)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("bucket '{id}' not found")))?;
        serde_json::to_value(updated).map_err(|e| MonarrError::Internal(e.to_string()))
    }

    pub(super) async fn cp_delete_bucket(&self, id: &str) -> Result<Value> {
        self.ensure_mutations_allowed("delete_bucket").await?;
        let deleted = self.db.delete_library_bucket(id).await?;
        if !deleted {
            return Err(MonarrError::NotFound(format!("bucket '{id}' not found")));
        }
        Ok(json!({ "deleted": true, "id": id }))
    }

    #[cfg(feature = "media-library")]
    pub(super) async fn cp_update_library_item(&self, id: &str, req: Value) -> Result<Value> {
        let obj = req
            .as_object()
            .ok_or_else(|| MonarrError::Parse("library patch must be a JSON object".into()))?;
        let mut item = self
            .db
            .get_catalog_item(id)
            .await?
            .ok_or_else(|| MonarrError::NotFound(format!("catalog item '{id}' not found")))?;
        self.gate_media_kind(Some(item.kind))?;
        self.ensure_mutations_allowed_for_kind(item.kind, "update_library_item")
            .await?;

        let mut changed = false;
        if let Some(mon) = obj.get("monitored").and_then(Value::as_bool) {
            item.monitored = mon;
            changed = true;
        }
        if let Some(qp) = obj
            .get("quality_profile")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            item.quality_profile = qp.to_string();
            changed = true;
        }
        if let Some(rp) = obj
            .get("root_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            item.root_path = self
                .validate_root_path_in_media_roots(rp, Some(item.kind))
                .await?;
            changed = true;
        }
        if changed {
            item.updated_at = chrono::Utc::now();
            self.db.upsert_catalog_item(&item).await?;
        }

        if obj.contains_key("bucket_id") {
            let bucket_val = obj
                .get("bucket_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(bid) = bucket_val {
                if self.db.get_library_bucket(bid).await?.is_none() {
                    return Err(MonarrError::NotFound(format!("bucket '{bid}' not found")));
                }
            }
            self.db.set_catalog_item_bucket(id, bucket_val).await?;
        }

        let bucket_id = self.db.get_catalog_item_bucket(id).await?;
        let mut val =
            serde_json::to_value(&item).map_err(|e| MonarrError::Internal(e.to_string()))?;
        if let Some(map) = val.as_object_mut() {
            map.insert(
                "bucket_id".to_string(),
                bucket_id.map(Value::String).unwrap_or(Value::Null),
            );
        }
        Ok(val)
    }

    pub(super) async fn cp_unified_search(
        &self,
        query: &str,
        sources: Option<&str>,
        #[cfg_attr(not(feature = "media-feeds"), allow(unused_variables))] youtube_all: bool,
        #[cfg_attr(not(feature = "media-feeds"), allow(unused_variables))] language: Option<&str>,
    ) -> Result<Value> {
        let started = Instant::now();
        let q = query.trim();
        if q.is_empty() {
            return Err(MonarrError::Parse("search query cannot be empty".into()));
        }

        let selected: HashSet<String> = match sources.map(str::trim).filter(|s| !s.is_empty()) {
            None | Some("all") => ["tv", "movie", "youtube", "podcast"]
                .into_iter()
                .map(ToOwned::to_owned)
                .collect(),
            Some(raw) => raw
                .split(',')
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| matches!(s.as_str(), "tv" | "movie" | "youtube" | "podcast"))
                .collect(),
        };
        let want_tv = selected.contains("tv");
        let want_movie = selected.contains("movie");
        let want_youtube = selected.contains("youtube");
        let want_podcast = selected.contains("podcast");

        // Metadata lookup resolves provider identities. Only bucket annotations
        // are needed here, keyed by the resulting catalog item ID.
        #[cfg(any(feature = "media-tv", feature = "media-movies"))]
        let item_buckets = if want_tv || want_movie {
            self.db.list_catalog_item_buckets().await?
        } else {
            HashMap::new()
        };

        let mut yt_by_id: HashMap<String, (String, Option<String>)> = HashMap::new();
        if let Ok((channels, _)) = self
            .db
            .list_youtube_channels(None, None, None, 500, 0)
            .await
        {
            for ch in channels {
                yt_by_id.insert(ch.channel_id.clone(), (ch.channel_id, ch.bucket_id));
            }
        }

        let mut rss_by_url: HashMap<String, (String, Option<String>)> = HashMap::new();
        if let Ok((feeds, _)) = self.db.list_rss_feeds(None, 500, 0).await {
            for f in feeds {
                rss_by_url.insert(f.feed_url.to_ascii_lowercase(), (f.id, f.bucket_id));
            }
        }

        let tv_fut = async {
            if !want_tv {
                return None;
            }
            #[cfg(feature = "media-tv")]
            {
                match tokio::time::timeout(
                    UNIFIED_SOURCE_TIMEOUT,
                    self.media.metadata_lookup(MediaKind::Tv, q, None),
                )
                .await
                {
                    Ok(Ok(val)) => {
                        let arr = val
                            .get("candidates")
                            .or_else(|| val.get("results"))
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        let note = val
                            .get("note")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned);
                        let mut items = Vec::new();
                        for c in arr.into_iter().take(10) {
                            let title = c
                                .get("title")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .trim()
                                .to_string();
                            if title.is_empty() {
                                continue;
                            }
                            let Ok((ext_id, hints)) = search_metadata(MediaKind::Tv, &c) else {
                                continue;
                            };
                            let existing = c.get("catalog_item_id").and_then(Value::as_str);
                            let network = c
                                .get("network_or_studio")
                                .or_else(|| c.get("network"))
                                .and_then(Value::as_str);
                            let year = c.get("year").and_then(Value::as_u64);
                            let subtitle = match (network, year) {
                                (Some(net), Some(yr)) if !net.is_empty() => format!("{net} · {yr}"),
                                (Some(net), None) if !net.is_empty() => net.to_string(),
                                (_, Some(yr)) => format!("TV Series · {yr}"),
                                _ => "TV Series".to_string(),
                            };
                            items.push(json!({
                                "source": "tv",
                                "external_id": ext_id.unwrap_or_default(),
                                "tmdb_id": hints.tmdb_id,
                                "tvdb_id": hints.tvdb_id,
                                "tvmaze_id": hints.tvmaze_id,
                                "imdb_id": hints.imdb_id,
                                "title": title,
                                "subtitle": subtitle,
                                "original_language": c.get("original_language"),
                                "year": year,
                                "poster_url": c.get("poster_url").cloned().unwrap_or(Value::Null),
                                "overview": c.get("overview").cloned().unwrap_or(Value::Null),
                                "feed_url": Value::Null,
                                "channel_url": Value::Null,
                                "already_in_library": existing.is_some(),
                                "existing_item_id": existing,
                                "existing_bucket_id": existing.and_then(|id| item_buckets.get(id)),
                            }));
                        }
                        let count = items.len();
                        Some((
                            items,
                            json!({
                                "source": "tv",
                                "ok": true,
                                "count": count,
                                "message": note,
                            }),
                        ))
                    }
                    Ok(Err(e)) => Some((
                        Vec::new(),
                        json!({
                            "source": "tv",
                            "ok": false,
                            "count": 0,
                            "message": e.to_string(),
                        }),
                    )),
                    Err(_) => Some((
                        Vec::new(),
                        json!({
                            "source": "tv",
                            "ok": false,
                            "count": 0,
                            "message": "TV search timed out",
                        }),
                    )),
                }
            }
            #[cfg(not(feature = "media-tv"))]
            {
                Some((
                    Vec::new(),
                    json!({ "source": "tv", "ok": false, "count": 0, "message": "TV module not compiled" }),
                ))
            }
        };

        let movie_fut = async {
            if !want_movie {
                return None;
            }
            #[cfg(feature = "media-movies")]
            {
                match tokio::time::timeout(
                    UNIFIED_SOURCE_TIMEOUT,
                    self.media.metadata_lookup(MediaKind::Movie, q, None),
                )
                .await
                {
                    Ok(Ok(val)) => {
                        let arr = val
                            .get("candidates")
                            .or_else(|| val.get("results"))
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        let note = val
                            .get("note")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned);
                        if arr.is_empty()
                            && note
                                .as_deref()
                                .is_some_and(|n| n.to_ascii_lowercase().contains("tmdb_api_key"))
                        {
                            return Some((
                                Vec::new(),
                                json!({
                                    "source": "movie",
                                    "ok": false,
                                    "count": 0,
                                    "message": "TMDB API key not configured in Settings",
                                }),
                            ));
                        }
                        let mut items = Vec::new();
                        for c in arr.into_iter().take(10) {
                            let title = c
                                .get("title")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .trim()
                                .to_string();
                            if title.is_empty() {
                                continue;
                            }
                            let Ok((ext_id, hints)) = search_metadata(MediaKind::Movie, &c) else {
                                continue;
                            };
                            let existing = c.get("catalog_item_id").and_then(Value::as_str);
                            let year = c.get("year").and_then(Value::as_u64);
                            let subtitle = match year {
                                Some(yr) => format!("Movie · {yr}"),
                                None => "Movie".to_string(),
                            };
                            items.push(json!({
                                "source": "movie",
                                "external_id": ext_id.unwrap_or_default(),
                                "tmdb_id": hints.tmdb_id,
                                "tvdb_id": hints.tvdb_id,
                                "tvmaze_id": hints.tvmaze_id,
                                "imdb_id": hints.imdb_id,
                                "title": title,
                                "subtitle": subtitle,
                                "original_language": c.get("original_language"),
                                "year": year,
                                "poster_url": c.get("poster_url").cloned().unwrap_or(Value::Null),
                                "overview": c.get("overview").cloned().unwrap_or(Value::Null),
                                "feed_url": Value::Null,
                                "channel_url": Value::Null,
                                "already_in_library": existing.is_some(),
                                "existing_item_id": existing,
                                "existing_bucket_id": existing.and_then(|id| item_buckets.get(id)),
                            }));
                        }
                        let count = items.len();
                        Some((
                            items,
                            json!({
                                "source": "movie",
                                "ok": true,
                                "count": count,
                                "message": note,
                            }),
                        ))
                    }
                    Ok(Err(e)) => Some((
                        Vec::new(),
                        json!({
                            "source": "movie",
                            "ok": false,
                            "count": 0,
                            "message": e.to_string(),
                        }),
                    )),
                    Err(_) => Some((
                        Vec::new(),
                        json!({
                            "source": "movie",
                            "ok": false,
                            "count": 0,
                            "message": "Movie search timed out",
                        }),
                    )),
                }
            }
            #[cfg(not(feature = "media-movies"))]
            {
                Some((
                    Vec::new(),
                    json!({ "source": "movie", "ok": false, "count": 0, "message": "Movies module not compiled" }),
                ))
            }
        };

        let youtube_fut = async {
            if !want_youtube {
                return None;
            }
            #[cfg(feature = "media-feeds")]
            {
                match tokio::time::timeout(
                    UNIFIED_SOURCE_TIMEOUT,
                    self.youtube
                        .search_channels_for_unified(q, 8, youtube_all, language),
                )
                .await
                {
                    Ok(Ok(rows)) => {
                        let mut items = Vec::new();
                        let mut seen = HashSet::new();
                        for r in rows {
                            let cid = r
                                .get("channel_id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .trim()
                                .to_string();
                            if cid.is_empty() || !seen.insert(cid.clone()) {
                                continue;
                            }
                            let title = r
                                .get("title")
                                .and_then(Value::as_str)
                                .unwrap_or(&cid)
                                .to_string();
                            let existing = yt_by_id.get(&cid);
                            items.push(json!({
                                "source": "youtube",
                                "external_id": cid,
                                "official": r.get("official") == Some(&Value::Bool(true)),
                                "language": r.get("language"),
                                "language_name": r.get("language_name"),
                                "subscriber_count": r.get("subscriber_count"),
                                "subscriber_text": r.get("subscriber_text"),
                                "handle": r.get("handle"),
                                "title": title,
                                "subtitle": r.get("subtitle").cloned().unwrap_or_else(|| json!("YouTube Channel")),
                                "year": Value::Null,
                                "poster_url": r.get("thumbnail_url").cloned().unwrap_or(Value::Null),
                                "overview": r.get("overview").cloned().unwrap_or(Value::Null),
                                "feed_url": Value::Null,
                                "channel_url": r.get("channel_url").cloned().unwrap_or(Value::Null),
                                "already_in_library": existing.is_some(),
                                "existing_item_id": existing.map(|(id, _)| id.clone()),
                                "existing_bucket_id": existing.and_then(|(_, b)| b.clone()),
                            }));
                        }
                        let count = items.len();
                        Some((
                            items,
                            json!({
                                "source": "youtube",
                                "ok": true,
                                "count": count,
                                "message": Value::Null,
                            }),
                        ))
                    }
                    Ok(Err(e)) => Some((
                        Vec::new(),
                        json!({
                            "source": "youtube",
                            "ok": false,
                            "count": 0,
                            "message": e.to_string(),
                        }),
                    )),
                    Err(_) => Some((
                        Vec::new(),
                        json!({
                            "source": "youtube",
                            "ok": false,
                            "count": 0,
                            "message": "YouTube search timed out",
                        }),
                    )),
                }
            }
            #[cfg(not(feature = "media-feeds"))]
            {
                Some((
                    Vec::new(),
                    json!({ "source": "youtube", "ok": false, "count": 0, "message": "Feeds module not compiled" }),
                ))
            }
        };

        let podcast_fut = async {
            if !want_podcast {
                return None;
            }
            if q.starts_with("http://") || q.starts_with("https://") {
                #[cfg(feature = "media-feeds")]
                {
                    match tokio::time::timeout(
                        UNIFIED_SOURCE_TIMEOUT,
                        self.rss_feeds.probe_feed_for_unified(q),
                    )
                    .await
                    {
                        Ok(Ok(meta)) => {
                            let existing = rss_by_url.get(&q.to_ascii_lowercase());
                            let item_count =
                                meta.get("item_count").and_then(Value::as_u64).unwrap_or(0);
                            let item = json!({
                                "source": "podcast",
                                "external_id": q,
                                "title": meta.get("title").cloned().unwrap_or_else(|| json!(q)),
                                "subtitle": format!("RSS Feed · {item_count} items"),
                                "year": Value::Null,
                                "poster_url": meta.get("artwork_url").cloned().unwrap_or(Value::Null),
                                "overview": meta.get("description").cloned().unwrap_or(Value::Null),
                                "feed_url": q,
                                "channel_url": Value::Null,
                                "already_in_library": existing.is_some(),
                                "existing_item_id": existing.map(|(id, _)| id.clone()),
                                "existing_bucket_id": existing.and_then(|(_, b)| b.clone()),
                            });
                            return Some((
                                vec![item],
                                json!({ "source": "podcast", "ok": true, "count": 1, "message": Value::Null }),
                            ));
                        }
                        Ok(Err(e)) => {
                            return Some((
                                Vec::new(),
                                json!({ "source": "podcast", "ok": false, "count": 0, "message": e.to_string() }),
                            ));
                        }
                        Err(_) => {
                            return Some((
                                Vec::new(),
                                json!({ "source": "podcast", "ok": false, "count": 0, "message": "Podcast feed probe timed out" }),
                            ));
                        }
                    }
                }
                #[cfg(not(feature = "media-feeds"))]
                {
                    return Some((
                        Vec::new(),
                        json!({ "source": "podcast", "ok": false, "count": 0, "message": "Feeds module not compiled" }),
                    ));
                }
            }

            let res =
                tokio::time::timeout(UNIFIED_SOURCE_TIMEOUT, self.search_itunes_podcasts(q, 10))
                    .await;
            match res {
                Ok(Ok(rows)) => {
                    let mut items = Vec::new();
                    for r in rows {
                        let Some(feed_url) = r
                            .get("feedUrl")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
                        else {
                            continue;
                        };
                        let title = r
                            .get("collectionName")
                            .or_else(|| r.get("trackName"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        if title.is_empty() {
                            continue;
                        }
                        let ext_id = r
                            .get("collectionId")
                            .and_then(Value::as_u64)
                            .map(|n| n.to_string())
                            .unwrap_or_else(|| feed_url.to_string());
                        let artist = r
                            .get("artistName")
                            .and_then(Value::as_str)
                            .unwrap_or("Podcast");
                        let poster = r
                            .get("artworkUrl600")
                            .or_else(|| r.get("artworkUrl100"))
                            .cloned()
                            .unwrap_or(Value::Null);
                        let genre = r
                            .get("primaryGenreName")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned);
                        let existing = rss_by_url.get(&feed_url.to_ascii_lowercase());
                        items.push(json!({
                            "source": "podcast",
                            "external_id": ext_id,
                            "title": title,
                            "subtitle": artist,
                            "year": Value::Null,
                            "poster_url": poster,
                            "overview": genre,
                            "feed_url": feed_url,
                            "channel_url": Value::Null,
                            "already_in_library": existing.is_some(),
                            "existing_item_id": existing.map(|(id, _)| id.clone()),
                            "existing_bucket_id": existing.and_then(|(_, b)| b.clone()),
                        }));
                    }
                    let count = items.len();
                    Some((
                        items,
                        json!({
                            "source": "podcast",
                            "ok": true,
                            "count": count,
                            "message": Value::Null,
                        }),
                    ))
                }
                Ok(Err(e)) => Some((
                    Vec::new(),
                    json!({
                        "source": "podcast",
                        "ok": false,
                        "count": 0,
                        "message": e.to_string(),
                    }),
                )),
                Err(_) => Some((
                    Vec::new(),
                    json!({
                        "source": "podcast",
                        "ok": false,
                        "count": 0,
                        "message": "Podcast search timed out",
                    }),
                )),
            }
        };

        let (r_tv, r_mv, r_yt, r_pod) = tokio::join!(tv_fut, movie_fut, youtube_fut, podcast_fut);

        let mut results = Vec::new();
        let mut source_status = Vec::new();
        for res in [r_tv, r_mv, r_yt, r_pod].into_iter().flatten() {
            results.extend(res.0);
            source_status.push(res.1);
        }

        Ok(json!({
            "query": q,
            "duration_ms": started.elapsed().as_millis() as u64,
            "results": results,
            "source_status": source_status,
        }))
    }

    async fn search_itunes_podcasts(&self, query: &str, limit: usize) -> Result<Vec<Value>> {
        let mut url = url::Url::parse("https://itunes.apple.com/search")
            .map_err(|e| MonarrError::Internal(e.to_string()))?;
        url.query_pairs_mut()
            .append_pair("media", "podcast")
            .append_pair("entity", "podcast")
            .append_pair("limit", &limit.clamp(1, 20).to_string())
            .append_pair("term", query);

        let mut resp = self
            .http_client
            .get(url)
            .timeout(UNIFIED_SOURCE_TIMEOUT)
            .send()
            .await
            .map_err(|e| MonarrError::Network(format!("iTunes podcast search failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "iTunes podcast search returned HTTP {}",
                resp.status()
            )));
        }
        let mut buf = Vec::new();
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| MonarrError::Network(format!("iTunes podcast read failed: {e}")))?
        {
            let rem = MAX_ITUNES_BODY_BYTES.saturating_sub(buf.len());
            if rem == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..chunk.len().min(rem)]);
        }
        let parsed: Value = serde_json::from_slice(&buf)
            .map_err(|e| MonarrError::Network(format!("iTunes podcast JSON invalid: {e}")))?;
        Ok(parsed
            .get("results")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    pub(super) async fn cp_unified_search_add(&self, req: Value) -> Result<Value> {
        let source = req
            .get("source")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        if !matches!(source.as_str(), "tv" | "movie" | "youtube" | "podcast") {
            return Err(MonarrError::Parse(format!(
                "invalid source '{source}'; expected tv, movie, youtube, or podcast"
            )));
        }

        #[cfg_attr(
            not(any(
                feature = "media-tv",
                feature = "media-movies",
                feature = "media-feeds"
            )),
            allow(unused_variables)
        )]
        let title = req
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| MonarrError::Parse("missing 'title'".into()))?
            .to_string();

        let bucket_id = req
            .get("bucket_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let bucket_row = match bucket_id.as_deref() {
            Some(bid) => Some(
                self.db
                    .get_library_bucket(bid)
                    .await?
                    .ok_or_else(|| MonarrError::NotFound(format!("bucket '{bid}' not found")))?,
            ),
            None => None,
        };

        let explicit_root = req
            .get("root_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        if let Some(ref rp) = explicit_root {
            self.validate_root_path_in_media_roots(rp, None).await?;
        }
        #[cfg_attr(
            not(any(
                feature = "media-tv",
                feature = "media-movies",
                feature = "media-feeds"
            )),
            allow(unused_variables)
        )]
        let effective_root = explicit_root.or_else(|| {
            bucket_row
                .as_ref()
                .and_then(|b| b.default_root_path.clone())
        });
        #[cfg_attr(
            not(any(feature = "media-tv", feature = "media-movies")),
            allow(unused_variables)
        )]
        let effective_profile = req
            .get("quality_profile")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                bucket_row
                    .as_ref()
                    .and_then(|b| b.default_quality_profile.clone())
            });

        match source.as_str() {
            "tv" | "movie" => {
                #[cfg(any(feature = "media-tv", feature = "media-movies"))]
                {
                    let kind = if source == "tv" {
                        MediaKind::Tv
                    } else {
                        MediaKind::Movie
                    };
                    self.gate(kind.catalog_module()?)?;
                    self.ensure_mutations_allowed_for_kind(kind, "unified_search_add")
                        .await?;
                    let year = req
                        .get("year")
                        .and_then(Value::as_u64)
                        .and_then(|y| u16::try_from(y).ok());
                    let (external_id, hints) = search_metadata(kind, &req)?;
                    let mut expected = None;
                    for key in ["catalog_item_id", "existing_item_id"] {
                        if let Some(id) = req
                            .get(key)
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            if expected.as_deref().is_some_and(|prev| prev != id) {
                                return Err(MonarrError::Policy(
                                    "conflicting catalog item IDs".into(),
                                ));
                            }
                            expected = Some(id.to_owned());
                        }
                    }
                    let monitored = req
                        .get("monitored")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    let add_req = AddCatalogRequest {
                        kind,
                        title,
                        year,
                        external_id,
                        quality_profile: effective_profile,
                        monitored,
                        root_path: effective_root.map(PathBuf::from),
                    };
                    let (id, bucket_id, already_in_library) = self
                        .media
                        .add_search_item(add_req, hints, bucket_id, expected)
                        .await?;
                    Ok(json!({
                        "ok": true,
                        "source": source,
                        "id": id,
                        "bucket_id": bucket_id,
                        "already_in_library": already_in_library,
                    }))
                }
                #[cfg(not(any(feature = "media-tv", feature = "media-movies")))]
                {
                    Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
                }
            }
            "youtube" => {
                #[cfg(feature = "media-feeds")]
                {
                    self.gate(ModuleId::MediaFeeds)?;
                    self.ensure_mutations_allowed("unified_search_add_youtube")
                        .await?;
                    let official_query = req
                        .get("youtube_official_query")
                        .map(|query| {
                            query
                                .as_str()
                                .map(str::trim)
                                .filter(|q| !q.is_empty())
                                .ok_or_else(|| {
                                    MonarrError::Parse(
                                        "missing official channel search query".into(),
                                    )
                                })
                        })
                        .transpose()?;
                    let input = if official_query.is_some() {
                        let id = req["external_id"]
                            .as_str()
                            .filter(|id| monarr_arr::domains::youtube::is_valid_channel_id(id))
                            .ok_or_else(|| {
                                MonarrError::Parse("invalid official channel ID".into())
                            })?;
                        if req.get("channel_url").is_some_and(|url| {
                            url != &format!("https://www.youtube.com/channel/{id}")
                        }) {
                            return Err(MonarrError::Policy(
                                "Conflicting YouTube channel URL and ID.".into(),
                            ));
                        }
                        id.to_owned()
                    } else if let Some(url) = req
                        .get("channel_url")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        parse_http_url(url, "channel_url")?
                    } else if let Some(ext) = req
                        .get("external_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        ext.to_string()
                    } else {
                        title
                    };
                    let res = self
                        .youtube
                        .add_searched_channel(
                            monarr_arr::domains::youtube::AddChannelReq {
                                input,
                                download_enabled: Some(
                                    req.get("monitored")
                                        .and_then(Value::as_bool)
                                        .unwrap_or(true),
                                ),
                                backfill_limit: None,
                                preset_id: req
                                    .get("preset_id")
                                    .and_then(Value::as_str)
                                    .map(ToOwned::to_owned),
                                bucket_id: bucket_id.clone(),
                                root_path_override: effective_root,
                            },
                            official_query,
                        )
                        .await?;
                    let ch_id = res
                        .pointer("/channel/channel_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    Ok(json!({
                        "ok": true,
                        "source": "youtube",
                        "id": ch_id,
                        "bucket_id": bucket_id,
                    }))
                }
                #[cfg(not(feature = "media-feeds"))]
                {
                    Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
                }
            }
            "podcast" => {
                #[cfg(feature = "media-feeds")]
                {
                    self.gate(ModuleId::MediaFeeds)?;
                    self.ensure_mutations_allowed("unified_search_add_podcast")
                        .await?;
                    let feed_url =
                        req.get("feed_url").and_then(Value::as_str).ok_or_else(|| {
                            MonarrError::Parse("missing 'feed_url' for podcast source".into())
                        })?;
                    let feed_url = parse_http_url(feed_url, "feed_url")?;
                    let res = self
                        .rss_feeds
                        .add_feed(monarr_arr::domains::feeds::AddRssFeedReq {
                            feed_url,
                            title: Some(title),
                            feed_kind: Some("podcast".to_string()),
                            enabled: Some(
                                req.get("monitored")
                                    .and_then(Value::as_bool)
                                    .unwrap_or(true),
                            ),
                            output_root: effective_root,
                            bucket_id: bucket_id.clone(),
                            ..Default::default()
                        })
                        .await?;
                    let feed_id = res
                        .pointer("/feed/id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    Ok(json!({
                        "ok": true,
                        "source": "podcast",
                        "id": feed_id,
                        "bucket_id": bucket_id,
                    }))
                }
                #[cfg(not(feature = "media-feeds"))]
                {
                    Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
                }
            }
            _ => unreachable!(),
        }
    }

    #[cfg(all(feature = "media-feeds", feature = "media-library"))]
    pub(super) async fn fetch_interactive_youtube_fallback(
        &self,
        item: &monarr_core::CatalogItem,
        query: &str,
    ) -> Vec<monarr_media::sonarr_radarr::YouTubeSearchCandidate> {
        let q = query.trim();
        if q.is_empty() {
            return Vec::new();
        }
        let Ok(Ok(rows)) = tokio::time::timeout(
            INTERACTIVE_YOUTUBE_TIMEOUT,
            self.youtube.search_youtube_candidates(item, q, 8),
        )
        .await
        else {
            return Vec::new();
        };
        Self::interactive_videos(rows)
    }

    #[cfg(all(feature = "media-feeds", feature = "media-library"))]
    pub(super) fn interactive_videos(
        rows: Vec<Value>,
    ) -> Vec<monarr_media::sonarr_radarr::YouTubeSearchCandidate> {
        rows.into_iter()
            .filter_map(|v| {
                let video_id = v.get("video_id").and_then(Value::as_str)?.to_string();
                let title = v
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or(&video_id)
                    .to_string();
                let channel = v
                    .get("channel")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let duration_secs = v.get("duration_secs").and_then(Value::as_u64);
                let thumbnail_url = v
                    .get("thumbnail_url")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                let url = v
                    .get("webpage_url")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| format!("https://www.youtube.com/watch?v={video_id}"));
                Some(monarr_media::sonarr_radarr::YouTubeSearchCandidate {
                    video_id,
                    title,
                    channel,
                    language: v["language"].as_str().map(str::to_owned),
                    language_name: v["language_name"].as_str().map(str::to_owned),
                    subscriber_count: v["subscriber_count"].as_u64(),
                    subscriber_text: v["subscriber_text"].as_str().map(str::to_owned),
                    channel_id: v
                        .get("channel_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    duration_secs,
                    thumbnail_url,
                    url,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(feature = "media-tv", feature = "media-movies"))]
    #[test]
    fn unified_search_preserves_provider_namespace_through_ui_and_legacy_add() {
        for (kind, row, expected) in [
            (MediaKind::Tv, json!({"tvmaze_id": 77}), "tvmaze:77"),
            (MediaKind::Tv, json!({"tmdb_id": 77}), "tmdb:77"),
            (MediaKind::Tv, json!({"external_id": "77"}), "tvdb:77"),
            (MediaKind::Movie, json!({"external_id": "77"}), "tmdb:77"),
            (MediaKind::Movie, json!({"imdb_id": "tt123"}), "imdb:tt123"),
        ] {
            let (primary, hints) = search_metadata(kind, &row).unwrap();
            assert_eq!(primary.as_deref(), Some(expected));
            let (_, restored) = search_metadata(kind, &json!({"external_id": primary})).unwrap();
            assert_eq!(
                serde_json::to_value(hints).unwrap(),
                serde_json::to_value(restored).unwrap()
            );
        }
        assert!(search_metadata(
            MediaKind::Movie,
            &json!({"tmdb_id": 8, "external_id": "tmdb:7"})
        )
        .is_err());
    }

    #[cfg(feature = "media-feeds")]
    #[tokio::test]
    async fn unified_search_youtube_requires_evidence_and_rechecks_before_adding() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = dir.path().to_owned();
        cfg.general.db_path = Some(dir.path().join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.modules.media_feeds = true;
        let rt = MonarrRuntime::build(cfg).await.unwrap();
        let query = "example series";
        let now = chrono::Utc::now();
        rt.db
            .upsert_catalog_item(&monarr_core::CatalogItem {
                id: "show".into(),
                kind: MediaKind::Tv,
                title: "Example Series".into(),
                year: None,
                external_id: None,
                monitored: true,
                quality_profile: "default".into(),
                root_path: dir.path().join("show"),
                status: "wanted".into(),
                metadata_json: json!({}),
                created_at: now,
                updated_at: now,
            })
            .await
            .unwrap();
        let id = "UCAAAAAAAAAAAAAAAAAAAAAA";
        for channel in [id, "UCBBBBBBBBBBBBBBBBBBBBBB", "UCCCCCCCCCCCCCCCCCCCCCCC"] {
            rt.db
                .upsert_external_id(&monarr_core::ExternalIdRef {
                    catalog_item_id: "show".into(),
                    scheme: monarr_core::ExternalIdScheme::YouTubeChannel,
                    value: channel.into(),
                })
                .await
                .unwrap();
        }
        let response = rt.unified_search(query, Some("youtube")).await.unwrap();
        let rows = response["results"].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(response["source_status"][0]["count"], rows.len());
        assert!(rows.iter().all(|r| r["official"] == true));
        assert_eq!(rows[0]["external_id"], id);
        let fake = "UC1234567890123456789012";
        let mut add = json!({
            "source": "youtube", "title": "Submitted name", "monitored": false,
            "youtube_official_query": query, "external_id": id,
            "channel_url": format!("https://www.youtube.com/channel/{fake}")
        });
        assert!(matches!(
            rt.unified_search_add(add.clone()).await,
            Err(MonarrError::Policy(_))
        ));
        add["external_id"] = json!(fake);
        assert!(matches!(
            rt.unified_search_add(add.clone()).await,
            Err(MonarrError::Policy(_))
        ));
        assert!(rt.db.get_youtube_channel(fake).await.unwrap().is_none());
        add["external_id"] = json!(id);
        add["channel_url"] = rows[0]["channel_url"].clone();
        assert_eq!(rt.unified_search_add(add).await.unwrap()["id"], id);
        let saved = rt.db.get_youtube_channel(id).await.unwrap().unwrap();
        assert_eq!(saved.title, rows[0]["title"]);
        assert!(!saved.download_enabled);
    }

    #[tokio::test]
    async fn unified_search_add_preserves_validation_across_minimal_builds() {
        struct TempDirGuard(PathBuf);
        impl TempDirGuard {
            fn new(prefix: &str) -> Self {
                let p = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
                std::fs::create_dir_all(&p).expect("create temp dir");
                Self(p)
            }
        }
        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let tmp = TempDirGuard::new("monarr-unified-search-add-val");
        let mut cfg = MonarrConfig::default();
        cfg.general.data_dir = tmp.0.clone();
        cfg.general.db_path = Some(tmp.0.join("monarr.db"));
        cfg.general.lock_runtime_mutations = false;
        cfg.web.assistant_url = Some("http://127.0.0.1:9".to_string());
        let rt = MonarrRuntime::build(cfg).await.expect("build runtime");

        assert!(matches!(
            rt.cp_unified_search_add(json!({ "source": "invalid", "title": "Test" }))
                .await,
            Err(MonarrError::Parse(_))
        ));
        assert!(matches!(
            rt.cp_unified_search_add(json!({ "source": "tv", "title": "   " }))
                .await,
            Err(MonarrError::Parse(_))
        ));
        assert!(rt
            .cp_unified_search_add(json!({
                "source": "youtube",
                "title": "Test",
                "root_path": "relative/unsafe"
            }))
            .await
            .is_err());

        #[cfg(not(any(
            feature = "media-tv",
            feature = "media-movies",
            feature = "media-feeds"
        )))]
        {
            assert!(matches!(
                rt.cp_unified_search_add(json!({ "source": "tv", "title": "Valid" }))
                    .await,
                Err(MonarrError::ModuleNotCompiled(ModuleId::MediaTv))
            ));
            assert!(matches!(
                rt.cp_unified_search_add(json!({ "source": "youtube", "title": "Valid" }))
                    .await,
                Err(MonarrError::ModuleNotCompiled(ModuleId::MediaFeeds))
            ));
        }
    }
}
