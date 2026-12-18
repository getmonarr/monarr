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

    pub(super) async fn verify_catalog_video(
        &self,
        item: &CatalogItem,
        video_id: &str,
    ) -> Result<()> {
        let allowed = self.catalog_channels(item).await?;
        let (owner, _) = self.catalog_video_owner(video_id).await?;
        if !allowed.contains(&owner) {
            return Err(MonarrError::Policy(
                "This video is not from an official YouTube channel for this title.".into(),
            ));
        }
        Ok(())
    }

    async fn catalog_video_owner(&self, video_id: &str) -> Result<(String, String)> {
        #[cfg(test)]
        if let Some(base) = &self.test_innertube_base {
            return youtube_native_extractor::fetch_video_owner_at(
                &self.http,
                video_id,
                &format!("{base}/youtubei/v1/player"),
            )
            .await;
        }
        youtube_native_extractor::fetch_video_owner(&self.http, video_id).await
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
