use super::discovery::{Candidate, Mode};
use super::*;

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
    async fn catalog_channels(
        &self,
        item: &CatalogItem,
        mode: Mode,
    ) -> Result<(Vec<String>, Option<Candidate>)> {
        let ids = self.db.list_external_ids(&item.id).await?;
        let channels = official_channels(item, &ids)?;
        if !channels.is_empty() {
            return Ok((channels, None));
        }
        if let Some(channel) = tokio::time::timeout(
            Duration::from_secs(10),
            self.discover_series(item, &ids, mode),
        )
        .await
        .map_err(|_| {
            MonarrError::Network("Channel discovery timed out. Try again later.".into())
        })?? {
            return Ok((vec![channel.id.clone()], Some(channel)));
        }
        Err(MonarrError::Policy(
            "No official YouTube channel could be confirmed. You can link one in the title overview.".into(),
        ))
    }

    pub async fn search_youtube_candidates(
        &self,
        item: &CatalogItem,
        query: &str,
        limit: usize,
    ) -> Result<Vec<Value>> {
        let (allowed, publisher) = self.catalog_channels(item, Mode::Search).await?;
        // The English directory name of a dubbed edition rarely produces
        // results on the localized channel. Keep any episode/search suffix.
        let localized = publisher
            .as_ref()
            .filter(|_| discovery::identity::split_locale(&item.title).1.is_some())
            .and_then(|channel| {
                query
                    .strip_prefix(&item.title)
                    .map(|rest| format!("{}{rest}", channel.name))
            });
        let mut videos = youtube_native_extractor::search_videos_innertube_at(
            &self.http,
            localized.as_deref().unwrap_or(query),
            limit,
            &allowed,
            self.discovery_test_base(),
        )
        .await?;
        if let Some(channel) = publisher {
            for video in &mut videos {
                if video["channel_id"] == channel.id {
                    channel.annotate(video);
                }
            }
        }
        Ok(videos)
    }

    /// Keep the edition selected by the background worker. Interactive
    /// discovery can choose a different localized title for the same series.
    pub async fn search_automatic_episode(
        &self,
        item: &CatalogItem,
        link: &AutomaticLink,
        episode: &str,
    ) -> Result<Vec<Value>> {
        if self.automatic_link(item).await?.as_ref() != Some(link) {
            return Err(MonarrError::Policy(
                "The automatic channel has changed.".into(),
            ));
        }
        youtube_native_extractor::search_videos_innertube_at(
            &self.http,
            &format!("{} {episode}", link.title),
            10,
            std::slice::from_ref(&link.channel_id),
            self.discovery_test_base(),
        )
        .await
    }

    /// True when the native player identified the uploader. When it was
    /// unavailable the caller can go directly to the authorized helper.
    pub(super) async fn verify_catalog_video(
        &self,
        item: &CatalogItem,
        video_id: &str,
    ) -> Result<bool> {
        self.verify_catalog_video_for(item, video_id, None)
            .await
            .map(|(native, _)| native)
    }

    pub(super) async fn verify_catalog_video_for(
        &self,
        item: &CatalogItem,
        video_id: &str,
        expected_channel: Option<&str>,
    ) -> Result<(bool, String)> {
        let allowed = if let Some(channel) = expected_channel {
            self.recheck_automatic_link(item, channel).await?;
            vec![channel.to_owned()]
        } else {
            self.catalog_channels(item, Mode::Recheck).await?.0
        };
        let (owner, native) = match self.native_episode_details(video_id).await {
            Ok(details) => (details.0, true),
            Err(MonarrError::Network(_)) => (self.helper_episode_details(video_id).await?.0, false),
            Err(e) => return Err(e),
        };
        // Re-read links and catalog identity after player/helper latency. Only
        // accept the publisher freshly verified above for the same identity.
        let current = self
            .db
            .get_catalog_item(&item.id)
            .await?
            .ok_or_else(|| MonarrError::NotFound("Title not found".into()))?;
        let current_owner = if expected_channel.is_some() {
            self.automatic_link(&current)
                .await?
                .is_some_and(|link| link.channel_id == owner)
        } else {
            self.catalog_channels(&current, Mode::Cached)
                .await?
                .0
                .contains(&owner)
        };
        if !allowed.contains(&owner) || !current_owner {
            return Err(MonarrError::Policy(
                "This video is not from an official YouTube channel for this title.".into(),
            ));
        }
        Ok((native, owner))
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
    use monarr_core::{ExternalIdRef, ExternalIdScheme};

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
        assert!(official_channels(&item, &ids).unwrap().is_empty());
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

    const EN: &str = "UCu59yAFE8fM0sVNTipR4edw";
    const RU: &str = "UCRv76wLBC73jiP7LX4C3l8Q";
    const ES: &str = "UCuSo4gcgxJRf4Bzu43wwVyg";
    const CHANNELS: [(&str, &str, &str, &str); 3] = [
        (RU, "Маша и Медведь", "ru", "Russian"),
        (EN, "Masha and The Bear", "en", "English"),
        (ES, "Masha y el Oso", "es", "Spanish"),
    ];

    async fn directory_fixture(
        db: Database,
    ) -> (YouTubeEngine, Arc<AtomicU64>, tokio::task::JoinHandle<()>) {
        directory_with_original(db, None).await
    }

    async fn directory_with_original(
        db: Database,
        original: Option<&'static str>,
    ) -> (YouTubeEngine, Arc<AtomicU64>, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let count = Arc::new(AtomicU64::new(0));
        let requests = count.clone();
        let app = Router::new()
            .route("/dereferrer/series/136401", axum::routing::get(||async {
                r#"<div class="block" id="series_basic_info"><ul class="list-group">
                <li class="list-group-item clearfix"><strong>TheTVDB.com Series ID</strong><span>136401</span></li>
                <li class="list-group-item clearfix"><strong>On Other Sites</strong>
                <span><a href="https://www.facebook.com/ExamplePublisher">Facebook</a></span></li></ul></div>"#
            }))
            .route("/w/api.php", axum::routing::get(|axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>| async move {
                let title = q["srsearch"].strip_suffix(" haswbstatement:P2397").unwrap();
                let mut items = vec![json!({"title":"Q2667119"}), json!({"title":"Q4286066"})];
                if title == "masha and the" {
                    items.push(json!({"title":"Q123"}));
                } else if title == "invalid entity" {
                    items.push(json!({"title":"Q123}"}));
                }
                Json(json!({"query":{"search":items}}))
            }))
            .route("/sparql", axum::routing::get(move |axum::extract::Query(q): axum::extract::Query<HashMap<String, String>>| async move {
                requests.fetch_add(1, Ordering::Relaxed);
                let query = &q["query"];
                let mut rows: Vec<_> = CHANNELS.iter().map(|(id, name, lang, language)| json!({
                    "item":{"value":"http://www.wikidata.org/entity/Q2667119"},
                    "channel":{"value":id}, "name":{"value":name}, "label":{"value":"Masha and the Bear"},
                    "lang":{"value":lang}, "languageName":{"value":language}, "original":{"value":original},
                    "P4835":{"value":"136401"}, "P345":{"value":"tt1884856"},
                    "series":{"value":"true"}
                })).collect();
                if query.contains("VALUES ?item") {
                    assert!(query.contains("wd:Q2667119") && !query.contains("masha"));
                    if query.contains("wd:Q123 ") {
                        rows.push(json!({"item":{"value":"http://www.wikidata.org/entity/Q123"},
                            "label":{"value":"Masha and the Moon"}, "series":{"value":"true"},
                            "channel":{"value":OTHER}}));
                    }
                    // A similarly named band should not supply videos.
                    rows.push(json!({"item":{"value":"http://www.wikidata.org/entity/Q4286066"},
                        "label":{"value":"Masha and the Bears"}, "name":{"value":"Other band"},
                        "channel":{"value":OTHER}}));
                } else if query.contains("VALUES") {
                    assert!(query.contains("wdt:P4835 \"136401\""));
                    assert!(!query.contains("Masha") && !query.contains("library"));
                }
                Json(json!({"results":{"bindings":rows}}))
            }))
            .route("/youtubei/v1/browse", post(|Json(req): Json<Value>| async move {
                let id = &req["browseId"];
                let name = CHANNELS.iter().find(|c| c.0 == id).map(|c| c.1).unwrap_or("Other");
                let other = if id == EN { RU } else { EN };
                let card = json!({"gridChannelRenderer":{"channelId":other,
                    "navigationEndpoint":{"browseEndpoint":{"browseId":other}}}});
                let shelf = json!({"shelfRenderer":{"content":{"horizontalListRenderer":{"items":[card]}}}});
                let home = json!({"tabRenderer":{"title":"Home","selected":true,"content":{"sectionListRenderer":{
                    "contents":[{"itemSectionRenderer":{"contents":[shelf]}}]
                }}}});
                Json(json!({
                    "metadata":{"channelMetadataRenderer":{"externalId":id,"title":name,
                        "facebookProfileId":if id==EN {Some("ExamplePublisher")}else{None}}},
                    "contents":{"twoColumnBrowseResultsRenderer":{"tabs":[home]}},
                    "header":{"c4TabbedHeaderRenderer":{"channelId":id,"title":name,
                    "subscriberCountText":{"simpleText": if id == EN {"21.5M subscribers"} else {"@other"}},
                    "badges":[{"metadataBadgeRenderer":{"style":"BADGE_STYLE_TYPE_VERIFIED"}}]}}
                }))
            }))
            .route("/youtubei/v1/search", post(|Json(req): Json<Value>| async move {
                if req.get("params").is_some() {
                    return Json(json!({"contents":[
                        {"channelRenderer":{"channelId":OTHER,"subscriberCountText":{"simpleText":"89K subscribers"}}},
                        {"channelRenderer":{"channelId":EN}}
                    ]}));
                }
                assert!(!req["query"].as_str().unwrap().contains("(RU)"));
                Json(json!({"contents":[
                    {"videoRenderer":{"videoId":"imitator001","channelId":OTHER}},
                    {"videoRenderer":{"videoId":"russian0001","channelId":RU}},
                    {"videoRenderer":{"videoId":"english0001","channelId":EN}}
                ]}))
            }))
            .route("/youtubei/v1/player", post(|Json(req): Json<Value>| async move {
                let owner = if req["videoId"] == "english0001" { EN } else { OTHER };
                Json(json!({"videoDetails":{"videoId":req["videoId"],"channelId":owner,"author":"Masha"}}))
            }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let engine = YouTubeEngine::new(FeedsDomainConfig::default(), db, EventBus::default())
            .with_test_endpoints(&base, &base);
        (engine, count, server)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn automatic_episode_publishes_once_and_keeps_regular_tv_sources() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir()?;
        let db = Database::open_in_memory()?;
        let (engine, _, server) = directory_fixture(db.clone()).await;
        let mut item = series();
        item.title = "Masha and the Bear".into();
        item.metadata_json = json!({"tvdb_id":136401,"imdb_id":"tt1884856"});
        item.root_path = dir.path().join("show");
        db.upsert_catalog_item(&item).await?;
        let now = Utc::now();
        db.upsert_catalog_nodes_batch(&[CatalogNode {
            id: "episode".into(),
            node_kind: monarr_core::CatalogNodeKind::Episode,
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "First episode".into(),
            monitored: true,
            air_or_release_at: Some(now - chrono::Duration::days(1)),
            status: NodeStatus::Missing,
            cutoff_met: false,
            domain_meta: json!({}),
            created_at: now,
            updated_at: now,
        }])
        .await?;
        let auto = engine.refresh_automatic_link(&item).await?.unwrap();
        let helper = dir.path().join("helper");
        let probe = dir.path().join("ffprobe");
        std::fs::write(
            &helper,
            r#"#!/bin/sh
set -eu
if [ "$1" = "--version" ]; then echo "2026.12.12"; exit; fi
case "$*" in *'[language=en]'*english0001) ;; *) exit 1 ;; esac
echo grab >> "$(dirname "$0")/calls"
while [ "$1" != "-o" ]; do shift; done
echo "synthetic payload" > "$(dirname "$2")/english0001.mp4"
echo 'MONARR_META|{"id":"english0001","title":"First episode","duration":123}'
"#,
        )?;
        std::fs::write(
            &probe,
            r#"#!/bin/sh
echo '{"streams":[{"codec_type":"video"},{"codec_type":"audio","tags":{"language":"eng"}}]}'
"#,
        )?;
        for path in [&helper, &probe] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
        }
        {
            let mut cfg = engine.cfg.write().await;
            cfg.root_path = dir.path().to_path_buf();
            cfg.yt_dlp_bin = helper.to_string_lossy().into_owned();
            cfg.ffmpeg_bin = dir.path().join("ffmpeg").to_string_lossy().into_owned();
            cfg.sleep_between_downloads_secs = 0;
        }
        let grab = || {
            engine.grab_wanted_with_source_check(
                "show",
                Some("episode"),
                "https://youtu.be/english0001",
                true,
                Some((&auto.channel_id, &auto.language)),
                None,
                || std::future::ready(Ok(())),
            )
        };
        assert_eq!(grab().await?["node_status"], "available");
        assert!(grab().await.is_err());
        assert_eq!(std::fs::read_to_string(dir.path().join("calls"))?, "grab\n");
        let updated = db.get_catalog_item("show").await?.unwrap();
        assert!(updated.metadata_json.get("is_youtube").is_none());
        assert_eq!(updated.metadata_json["tvdb_id"], 136401);
        assert_eq!(updated.metadata_json["episode_file_count"], 1);
        assert!(db.list_external_ids("show").await?.is_empty());
        assert_eq!(engine.automatic_link(&updated).await?, Some(auto));
        server.abort();
        Ok(())
    }

    #[tokio::test]
    async fn automatic_links_require_independent_evidence_and_are_not_manual_or_feed_links() {
        let db = Database::open_in_memory().unwrap();
        let (engine, _, server) = directory_with_original(db.clone(), Some("ru")).await;
        let mut item = series();
        item.title = "Masha and the Bear".into();
        item.metadata_json = json!({"tvdb_id":136401,"imdb_id":"tt1884856"});
        db.upsert_catalog_item(&item).await.unwrap();
        let auto = engine.refresh_automatic_link(&item).await.unwrap().unwrap();
        assert_eq!((&*auto.channel_id, &*auto.language), (EN, "en"));
        let (original, rows) = engine
            .verified_original_uploads(&item, &auto, "Оригинал")
            .await
            .unwrap()
            .unwrap();
        assert_eq!((&*original.channel_id, &*original.language), (RU, "ru"));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["channel_id"], RU);
        assert_eq!(
            engine.automatic_link(&item).await.unwrap().as_ref(),
            Some(&auto)
        );
        assert_eq!(
            engine.automatic_link_schedule().await.unwrap().get("show"),
            Some(&true)
        );
        assert!(db.list_external_ids("show").await.unwrap().is_empty());
        assert!(db.get_youtube_channel(EN).await.unwrap().is_none());
        assert!(db
            .get_catalog_item("show")
            .await
            .unwrap()
            .unwrap()
            .metadata_json["is_youtube"]
            .is_null());
        let results = engine
            .search_automatic_episode(&item, &auto, "Test")
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["channel_id"], EN);
        assert_eq!(
            engine
                .verify_catalog_video_for(&item, "english0001", Some(EN))
                .await
                .unwrap()
                .1,
            EN
        );
        assert!(engine
            .verify_catalog_video_for(&item, "imitator001", Some(EN))
            .await
            .is_err());
        assert!(engine
            .verify_catalog_video_for(&item, "english0001", Some(RU))
            .await
            .is_err());

        let mut ru = item.clone();
        ru.id = "russian".into();
        ru.title.push_str(" (RU)");
        ru.root_path = PathBuf::from("/library").join(&ru.title);
        db.upsert_catalog_item(&ru).await.unwrap();
        let selected = engine.refresh_automatic_link(&ru).await.unwrap().unwrap();
        assert_eq!((&*selected.channel_id, &*selected.language), (RU, "ru"));
        // The Spanish channel has a verified header and a directory entry
        // but no reciprocal publisher link.
        let mut es = ru.clone();
        es.title = "Masha and the Bear (ES)".into();
        es.id = "spanish".into();
        es.root_path = PathBuf::from("/library").join(&es.title);
        db.upsert_catalog_item(&es).await.unwrap();
        assert!(engine.refresh_automatic_link(&es).await.unwrap().is_none());
        assert_eq!(
            engine
                .automatic_link_schedule()
                .await
                .unwrap()
                .get("spanish"),
            Some(&false)
        );

        let mut unmapped = ru.clone();
        unmapped.metadata_json = json!({});
        assert!(engine
            .refresh_automatic_link(&unmapped)
            .await
            .unwrap()
            .is_none());
        assert!(engine.refresh_automatic_link(&ru).await.unwrap().is_some());
        let mut missing_profile = ru.clone();
        missing_profile.quality_profile = "unresolved".into();
        assert!(engine
            .automatic_link(&missing_profile)
            .await
            .unwrap()
            .is_none());
        ru.monitored = false;
        assert!(engine.automatic_link(&ru).await.unwrap().is_none());
        ru.monitored = true;
        ru.metadata_json["tvdb_id"] = json!(11);
        assert!(engine.automatic_link(&ru).await.unwrap().is_none());
        db.upsert_external_id(&link(ExternalIdScheme::YouTubeChannel, OTHER))
            .await
            .unwrap();
        assert!(engine.automatic_link(&item).await.unwrap().is_none());
        assert!(engine
            .verify_catalog_video_for(&item, "english0001", Some(EN))
            .await
            .is_err());
        assert_eq!(
            engine.automatic_link_schedule().await.unwrap().get("show"),
            Some(&false)
        );
        server.abort();
    }

    #[tokio::test]
    async fn discover_on_search_separates_language_editions_and_rechecks_before_grab() {
        let db = Database::open_in_memory().unwrap();
        let (engine, count, server) = directory_fixture(db.clone()).await;
        let mut item = series();
        item.title = "Masha and the Bear".into();
        item.root_path = PathBuf::from("/library").join(&item.title);
        item.metadata_json = json!({"tvdb_id":136401,"imdb_id":"tt1884856"});
        db.upsert_catalog_item(&item).await.unwrap();
        assert_eq!(engine.cached_youtube_channel(&item, &[]).await, None);
        assert_eq!(count.load(Ordering::Relaxed), 0);
        let rows = engine
            .search_youtube_candidates(&item, &item.title, 1)
            .await
            .unwrap();
        assert_eq!(rows[0]["channel_id"], EN);
        assert_eq!(rows[0]["language_name"], "English");
        assert_eq!(rows[0]["subscriber_text"], "21.5M subscribers");
        assert_eq!(
            engine.cached_youtube_channel(&item, &[]).await.as_deref(),
            Some(EN)
        );
        assert!(db.list_external_ids(&item.id).await.unwrap().is_empty());
        assert!(db.get_youtube_channel(EN).await.unwrap().is_none());

        let mut dubbed = item.clone();
        dubbed.id = "dub".into();
        dubbed.title.push_str(" (RU)");
        dubbed.root_path = item.root_path.with_file_name(&dubbed.title);
        dubbed.metadata_json = json!({});
        db.upsert_catalog_item(&dubbed).await.unwrap();
        let rows = engine
            .search_youtube_candidates(&dubbed, &dubbed.title, 1)
            .await
            .unwrap();
        assert_eq!(rows[0]["channel_id"], RU);
        assert_eq!(rows[0]["language"], "ru");
        assert!(rows[0]["subscriber_count"].is_null());
        assert_eq!(count.load(Ordering::Relaxed), 1);
        dubbed.root_path = PathBuf::from("/elsewhere").join(&dubbed.title);
        assert!(engine
            .search_youtube_candidates(&dubbed, &dubbed.title, 1)
            .await
            .is_err());
        assert!(engine
            .verify_catalog_video(&item, "imitator001")
            .await
            .is_err());
        engine
            .verify_catalog_video(&item, "english0001")
            .await
            .unwrap();
        assert_eq!(count.load(Ordering::Relaxed), 3);

        item.metadata_json["imdb_id"] = json!("tt1111111");
        assert_eq!(engine.cached_youtube_channel(&item, &[]).await, None);
        assert!(matches!(
            engine
                .search_youtube_candidates(&item, &item.title, 1)
                .await,
            Err(MonarrError::Policy(_))
        ));
        item.external_id = Some("tvdb:123".into());
        assert!(matches!(
            engine
                .search_youtube_candidates(&item, &item.title, 1)
                .await,
            Err(MonarrError::Policy(_))
        ));
        db.upsert_external_id(&link(ExternalIdScheme::YouTubeChannel, OTHER))
            .await
            .unwrap();
        let rows = engine
            .search_youtube_candidates(&item, &item.title, 1)
            .await
            .unwrap();
        assert_eq!(rows[0]["channel_id"], OTHER);
        assert_eq!(count.load(Ordering::Relaxed), 4);
        server.abort();
    }

    #[tokio::test]
    async fn unified_search_uses_only_confirmed_links_and_localized_channel_ids() {
        let db = Database::open_in_memory().unwrap();
        let (engine, count, server) = directory_fixture(db.clone()).await;
        let search = |q| engine.search_channels_for_unified(q, 8, false, None);
        for unknown in [
            "Unknown Show",
            "The Bear",
            "the",
            "Masha and the Bear shorts",
            "!!!",
            "PL000000000000",
            "https://example.org/channel/UCu59yAFE8fM0sVNTipR4edw",
        ] {
            assert!(search(unknown).await.unwrap().is_empty());
        }
        assert!(search("invalid entity").await.is_err());
        // An ID supplied on Add must not disambiguate two candidate series.
        assert!(matches!(
            search("masha and the").await,
            Err(MonarrError::Policy(_))
        ));
        assert!(engine.confirm_feed("masha and the", EN).await.is_err());
        assert!(search("mash").await.unwrap().is_empty());
        let partial = search("masha").await.unwrap();
        assert_eq!(partial.len(), 3);
        assert!(partial
            .iter()
            .all(|c| c["official"] == true && c["channel_id"] != OTHER));
        assert_eq!(partial[0]["channel_id"], EN);
        assert_eq!(partial[0]["subscriber_count"], 21_500_000);
        assert_eq!(partial[0]["subscriber_text"], "21.5M subscribers");
        assert_eq!(partial[0]["language"], "en");
        assert_eq!(
            engine.confirm_feed("masha", RU).await.unwrap().channel_id,
            RU
        );
        assert!(engine.confirm_feed("masha", OTHER).await.is_err());
        assert_eq!(search("Masha and").await.unwrap().len(), 3);
        assert_eq!(search("Маша").await.unwrap()[0]["channel_id"], RU);
        let rows = engine
            .search_channels_for_unified("MASHA & the Bear", 1, false, Some("es"))
            .await
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["channel_id"], "UCuSo4gcgxJRf4Bzu43wwVyg");
        assert!(rows[0]["subtitle"].as_str().unwrap().contains("Spanish"));
        let russian = engine
            .search_channels_for_unified("Маша и Медведь", 8, false, Some("en"))
            .await
            .unwrap();
        assert_eq!(russian.len(), 3);
        assert_eq!(russian[0]["channel_id"], RU);
        for (query, id) in [
            ("Masha and the Bear (EN)", EN),
            ("Masha and the Bear (RU)", RU),
            ("masha and the bear (ru)", RU),
            ("masha (ru)", RU),
        ] {
            let rows = search(query).await.unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["channel_id"], id);
            assert_eq!(engine.confirm_feed(query, id).await.unwrap().channel_id, id);
        }
        assert!(engine
            .confirm_feed("Masha and the Bear (RU)", EN)
            .await
            .is_err());
        assert!(search("Masha and the Bear (DE)").await.unwrap().is_empty());
        // Even when official editions alone would fill the entire page.
        let all = engine
            .search_channels_for_unified("Masha and the Bear", 2, true, None)
            .await
            .unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0]["channel_id"], OTHER);
        assert_ne!(all[0]["official"], true);
        assert_eq!(all[1]["channel_id"], EN);
        assert_eq!(all[1]["official"], true);
        assert_eq!(all[0]["subscriber_count"], 89_000);
        assert!(all[0]["language"].is_null());
        assert_eq!(all[1]["subscriber_count"], 21_500_000);
        assert_eq!(all[1]["language_name"], "English");
        assert_eq!(search("Masha y el Oso").await.unwrap().len(), 3);
        assert_eq!(
            search("https://www.youtube.com/channel/UCu59yAFE8fM0sVNTipR4edw")
                .await
                .unwrap()
                .len(),
            1
        );
        let before = count.load(Ordering::Relaxed);
        assert_eq!(
            engine
                .confirm_feed("Masha and the Bear", RU)
                .await
                .unwrap()
                .channel_id,
            RU
        );
        assert_eq!(count.load(Ordering::Relaxed), before + 1);
        assert!(engine
            .confirm_feed("Masha and the Bear", OTHER)
            .await
            .is_err());
        let broad = engine
            .search_channels_for_unified(OTHER, 8, true, None)
            .await
            .unwrap();
        assert_eq!(broad[0]["channel_id"], OTHER);
        assert_eq!(broad[0]["official"], false);
        let mut item = series();
        item.title = "Test Series".into();
        db.upsert_catalog_item(&item).await.unwrap();
        db.upsert_manual_youtube_channel(
            OTHER,
            "Unrelated Title",
            None,
            &format!("https://www.youtube.com/channel/{OTHER}"),
            None,
            false,
            None,
        )
        .await
        .unwrap();
        assert!(search(OTHER).await.unwrap().is_empty());
        assert!(search("Test Series").await.unwrap().is_empty());
        db.upsert_external_id(&link(ExternalIdScheme::YouTubeChannel, OTHER))
            .await
            .unwrap();
        let rows = search("test series").await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["channel_id"], OTHER);
        assert_eq!(search("test").await.unwrap()[0]["channel_id"], OTHER);
        assert!(search("Unrelated Title").await.unwrap().is_empty());
        assert!(search("linked to").await.unwrap().is_empty());
        item.title = "Renamed".into();
        db.upsert_catalog_item(&item).await.unwrap();
        assert!(engine.confirm_feed("Test Series", OTHER).await.is_err());
        assert_eq!(search("renamed").await.unwrap().len(), 1);
        item.title = "Masha and the Bear (RU)".into();
        db.upsert_catalog_item(&item).await.unwrap();
        db.upsert_external_id(&link(ExternalIdScheme::YouTubeChannel, RU))
            .await
            .unwrap();
        for q in ["masha", "Masha and the Bear"] {
            let mixed = search(q).await.unwrap();
            assert_eq!(mixed.iter().filter(|c| c["channel_id"] == RU).count(), 1);
            assert!(mixed.iter().any(|c| c["channel_id"] == EN));
            assert_eq!(engine.confirm_feed(q, EN).await.unwrap().channel_id, EN);
        }
        // A failed refresh invalidates the earlier positive result.
        assert_eq!(search("Masha and the Bear (EN)").await.unwrap().len(), 1);
        let missing = format!("{}/missing", engine.test_api_base.as_deref().unwrap());
        let offline = engine.clone().with_test_endpoints(&missing, &missing);
        assert!(offline
            .confirm_feed("Masha and the Bear", EN)
            .await
            .is_err());
        assert!(offline
            .search_channels_for_unified("Masha and the Bear (EN)", 8, false, None)
            .await
            .is_err());
        server.abort();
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
