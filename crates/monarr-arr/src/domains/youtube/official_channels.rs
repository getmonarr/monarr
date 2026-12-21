use super::*;
use monarr_core::{ExternalIdRef, ExternalIdScheme};

/// A title, handle, subscription or YouTube badge is not proof of an
/// association with this catalog item. Explicit catalog links take precedence.
pub fn official_channels(item: &CatalogItem, ids: &[ExternalIdRef]) -> Result<Vec<String>> {
    let mut channels = Vec::new();
    match item.kind {
        MediaKind::Tv | MediaKind::Movie => {
            for ext in ids
                .iter()
                .filter(|id| id.scheme == ExternalIdScheme::YouTubeChannel)
            {
                if !is_valid_channel_id(&ext.value) {
                    return Err(MonarrError::Policy(
                        "Invalid linked YouTube channel ID.".into(),
                    ));
                }
                channels.push(ext.value.clone());
            }
            // Ms Rachel – Songs for Littles. https://www.msrachel.com/ links
            // directly to this channel ID. Require an unambiguous TVDB match.
            if channels.is_empty() && item.kind == MediaKind::Tv {
                let mut tvdb = ids.iter().filter(|id| id.scheme == ExternalIdScheme::Tvdb);
                if tvdb.next().is_some_and(|id| id.value == "433067")
                    && tvdb.next().is_none()
                    && item
                        .metadata_json
                        .get("tvdb_id")
                        .is_none_or(|v| v == 433067)
                {
                    channels.push("UCG2CL6EUjG8TVT1Tpl9nJdg".into());
                }
            }
        }
        MediaKind::ChannelFeed
            if item.metadata_json["source"] == "youtube"
                && item.metadata_json["source_kind"] == "channel" =>
        {
            if let Some(id) = item
                .external_id
                .as_deref()
                .filter(|id| is_valid_channel_id(id) && item.metadata_json["channel_id"] == *id)
            {
                channels.push(id.to_string());
            }
        }
        _ => {}
    }
    Ok(channels)
}

/// yt-dlp writes its cookie jar back on exit, including during metadata reads.
/// Never point it at the user's file. Own the private directory through cleanup
/// even if a task is cancelled between writing the file and starting the helper.
#[cfg(unix)]
struct MetadataCookies(PathBuf);

#[cfg(unix)]
impl MetadataCookies {
    fn create(raw: &str) -> Result<Self> {
        use std::io::Write;
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        let dir = std::env::temp_dir().join(format!("monarr-youtube-{}", Uuid::new_v4()));
        std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
        let jar = Self(dir.join("cookies.txt"));
        std::fs::OpenOptions::new()
            .write(true)
            .mode(0o600)
            .create_new(true)
            .open(&jar.0)?
            .write_all(raw.as_bytes())?;
        Ok(jar)
    }
}

#[cfg(unix)]
impl Drop for MetadataCookies {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        if let Some(dir) = self.0.parent() {
            let _ = std::fs::remove_dir(dir);
        }
    }
}

impl YouTubeEngine {
    async fn catalog_channels(&self, item: &CatalogItem) -> Result<Vec<String>> {
        let channels = official_channels(item, &self.db.list_external_ids(&item.id).await?)?;
        if channels.is_empty() {
            return Err(MonarrError::Policy(
                "No official YouTube channel is linked. Link a channel in the title overview before searching.".into(),
            ));
        }
        Ok(channels)
    }

    pub async fn search_youtube_candidates(
        &self,
        item: &CatalogItem,
        query: &str,
        limit: usize,
    ) -> Result<Vec<Value>> {
        let allowed = self.catalog_channels(item).await?;
        youtube_native_extractor::search_videos_innertube(&self.http, query, limit, &allowed).await
    }

    /// True when the native player identified the uploader. When it was
    /// unavailable the caller can go directly to the authorized helper.
    pub(super) async fn verify_catalog_video(
        &self,
        item: &CatalogItem,
        video_id: &str,
    ) -> Result<bool> {
        let allowed = self.catalog_channels(item).await?;
        let (owner, native) = match self.native_episode_details(video_id).await {
            Ok(details) => (details.0, true),
            Err(MonarrError::Network(_)) => (self.helper_episode_details(video_id).await?.0, false),
            Err(e) => return Err(e),
        };
        if !allowed.contains(&owner) || !self.catalog_channels(item).await?.contains(&owner) {
            return Err(MonarrError::Policy(
                "This video is not from an official YouTube channel for this title.".into(),
            ));
        }
        Ok(native)
    }

    /// Channel ID, title, UTC upload date (YYYYMMDD) and duration in seconds.
    /// A missing date or duration remains empty or zero, never inferred from search rank.
    pub async fn episode_video_details(
        &self,
        video_id: &str,
    ) -> Result<(String, String, String, u64)> {
        match self.native_episode_details(video_id).await {
            Ok(details)
                if details.1.trim().is_empty() || details.2.is_empty() || details.3 == 0 =>
            {
                match self.helper_episode_details(video_id).await {
                    Ok(more) if more.0 != details.0 => Err(MonarrError::Policy(
                        "YouTube sources disagree on the uploader.".into(),
                    )),
                    Ok(more) => Ok(more),
                    Err(e) => Err(e),
                }
            }
            Err(MonarrError::Network(_)) => self.helper_episode_details(video_id).await,
            other => other,
        }
    }

    async fn native_episode_details(
        &self,
        video_id: &str,
    ) -> Result<(String, String, String, u64)> {
        if !is_valid_youtube_video_id(video_id) {
            return Err(MonarrError::Parse("Invalid YouTube video ID".into()));
        }
        #[cfg(test)]
        let url = self
            .test_innertube_base
            .as_ref()
            .map(|base| format!("{base}/youtubei/v1/player"));
        #[cfg(not(test))]
        let url: Option<String> = None;
        youtube_native_extractor::episode_video_details(&self.http, video_id, url.as_deref()).await
    }

    #[cfg(unix)]
    async fn metadata_cookies(&self, cfg: &FeedsDomainConfig) -> Result<Option<MetadataCookies>> {
        let raw = self.load_vault_cookies_txt().await;
        let path = cfg.cookies_file.clone();
        if raw.is_none() && path.is_none() {
            return Ok(None);
        }
        tokio::task::spawn_blocking(move || {
            let cookies = match (raw, path) {
                (Some(raw), _) => raw,
                (_, Some(path)) => read_cookies_file_bounded_sync(&path)?,
                _ => return Ok(None),
            };
            MetadataCookies::create(&cookies).map(Some)
        })
        .await
        .map_err(|_| MonarrError::Internal("YouTube cookie preparation interrupted.".into()))?
    }

    async fn helper_episode_details(
        &self,
        video_id: &str,
    ) -> Result<(String, String, String, u64)> {
        let cfg = self.cfg.read().await.clone();
        let (engine, yt_dlp, _) = self.probe_engine_and_binaries().await;
        let helper = authorized_external_fallback(&cfg, &engine, &yt_dlp)
            .ok_or_else(|| MonarrError::Network("YouTube metadata helper unavailable.".into()))?;
        // No local config, postprocessing, playlist expansion or download.
        let url = format!("https://www.youtube.com/watch?v={video_id}");
        let mut args = vec![
            "--ignore-config",
            "--no-playlist",
            "--simulate",
            "--skip-download",
            "--no-cache-dir",
            "--no-warnings",
            "--print",
            "%(.{id,channel_id,title,upload_date,duration,live_status})j",
        ];
        let epoch = self.auth_revocation_epoch.load(Ordering::Acquire);
        #[cfg(unix)]
        let jar = self.metadata_cookies(&cfg).await?;
        #[cfg(unix)]
        if let Some(ref jar) = jar {
            let path = jar.0.to_str().ok_or_else(|| {
                MonarrError::Config("YouTube metadata cookie directory must use UTF-8.".into())
            })?;
            args.extend(["--cookies", path]);
        }
        let check_auth = || {
            if self.auth_revocation_epoch.load(Ordering::Acquire) != epoch {
                return Err(MonarrError::Policy(
                    "YouTube authentication changed during verification.".into(),
                ));
            }
            Ok(())
        };
        args.extend(["--", url.as_str()]);
        check_auth()?;
        let stdout = run_bounded_yt_dlp_json(&helper.bin, &args, 30)
            .await
            .map_err(|e| {
                MonarrError::Network(format!(
                    "YouTube metadata verification failed: {}",
                    youtube_helper_cause(&e.to_string())
                ))
            })?;
        check_auth()?;
        let details: Value = serde_json::from_slice(&stdout)
            .map_err(|_| MonarrError::Network("Invalid YouTube metadata.".into()))?;
        let owner = details["channel_id"].as_str().unwrap_or_default();
        if details["id"] != video_id
            || !is_valid_channel_id(owner)
            || matches!(
                details["live_status"].as_str(),
                Some("is_live" | "is_upcoming" | "post_live")
            )
        {
            return Err(MonarrError::Policy(
                "Cannot verify the requested YouTube video and channel.".into(),
            ));
        }
        let date = details["upload_date"]
            .as_str()
            .filter(|s| s.len() == 8 && NaiveDate::parse_from_str(s, "%Y%m%d").is_ok())
            .unwrap_or_default();
        Ok((
            owner.to_string(),
            details["title"].as_str().unwrap_or_default().to_string(),
            date.to_string(),
            details["duration"].as_f64().unwrap_or_default().round() as u64,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::post, Json, Router};

    const OFFICIAL: &str = "UCG2CL6EUjG8TVT1Tpl9nJdg";
    const OTHER: &str = "UC5PYHgAzJ1wLEidB58SK6Xw";

    fn series() -> CatalogItem {
        CatalogItem {
            id: "show".into(),
            kind: MediaKind::Tv,
            title: "Ms Rachel - Songs for Littles".into(),
            year: None,
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/library/show"),
            status: "wanted".into(),
            metadata_json: json!({"network":"YouTube", "is_youtube":true}),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn link(scheme: ExternalIdScheme, value: &str) -> ExternalIdRef {
        ExternalIdRef {
            catalog_item_id: "show".into(),
            scheme,
            value: value.into(),
        }
    }

    #[test]
    fn official_channels_follow_catalog_identity_and_explicit_links_only() {
        let mut item = series();
        assert!(official_channels(&item, &[]).unwrap().is_empty());
        let mut ids = vec![link(ExternalIdScheme::Tvdb, "433067")];
        item.metadata_json["tvdb_id"] = json!(433067);
        item.title = "Renamed series".into();
        assert_eq!(official_channels(&item, &ids).unwrap(), [OFFICIAL]);
        item.metadata_json["tvdb_id"] = json!(1234);
        assert!(official_channels(&item, &ids).unwrap().is_empty());
        item.metadata_json["tvdb_id"] = json!(433067);
        item.kind = MediaKind::Movie;
        assert!(official_channels(&item, &ids).unwrap().is_empty());
        item.kind = MediaKind::Tv;
        ids.push(link(ExternalIdScheme::YouTubeChannel, OTHER));
        assert_eq!(official_channels(&item, &ids).unwrap(), [OTHER]);
        ids.push(link(ExternalIdScheme::YouTubeChannel, OFFICIAL));
        assert_eq!(official_channels(&item, &ids).unwrap(), [OTHER, OFFICIAL]);
        ids.push(link(ExternalIdScheme::YouTubeChannel, "@msrachel"));
        assert!(official_channels(&item, &ids).is_err());

        item.kind = MediaKind::ChannelFeed;
        item.external_id = Some(OFFICIAL.into());
        item.metadata_json =
            json!({"source":"youtube","channel_id":OFFICIAL,"source_kind":"channel"});
        assert_eq!(official_channels(&item, &[]).unwrap(), [OFFICIAL]);
        item.metadata_json["source_kind"] = json!("playlist");
        assert!(official_channels(&item, &[]).unwrap().is_empty());
    }

    #[tokio::test]
    async fn catalog_grabs_recheck_the_player_before_staging_or_queueing() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let app = Router::new().route("/youtubei/v1/player", post(|Json(req): Json<Value>| async move {
            let owner = if req["videoId"] == "official001" { OFFICIAL } else { OTHER };
            Json(json!({"videoDetails": {"videoId":req["videoId"], "channelId":owner, "author":"Ms Rachel"}}))
        }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let tmp = tempfile::tempdir().unwrap();
        let db = Database::open_in_memory().unwrap();
        let engine = YouTubeEngine::new(
            FeedsDomainConfig::default(),
            db.clone(),
            EventBus::default(),
        )
        .with_test_endpoints(&base, &base);
        let mut item = series();
        item.root_path = tmp.path().to_owned();
        db.upsert_catalog_item(&item).await.unwrap();
        let grab = |id: &str| {
            engine.grab_video_or_url(
                serde_json::from_value(json!({
                    "catalog_item_id": item.id,
                    "video_id": id,
                    "url": format!("https://youtu.be/{id}"),
                    "channel_id": OFFICIAL,
                    "title": "Ms Rachel"
                }))
                .unwrap(),
            )
        };
        assert!(matches!(
            grab("official001").await,
            Err(MonarrError::Policy(_))
        ));
        db.upsert_external_id(&link(ExternalIdScheme::YouTubeChannel, OFFICIAL))
            .await
            .unwrap();
        assert!(matches!(
            engine
                .grab_wanted_video(&item.id, None, "https://youtu.be/imitator001")
                .await,
            Err(MonarrError::Policy(_))
        ));
        assert!(!item.root_path.join(".staging").exists());
        assert!(matches!(
            grab("imitator001").await,
            Err(MonarrError::Policy(_))
        ));
        assert!(db.get_youtube_video("imitator001").await.unwrap().is_none());
        assert_eq!(grab("official001").await.unwrap()["queued"], true);
        server.abort();
    }
}
