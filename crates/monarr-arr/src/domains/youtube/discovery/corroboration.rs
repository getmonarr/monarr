//! Independent evidence for automatic linking. A directory entry and a verified
//! badge alone do not identify which series a publisher represents.
use super::*;
use tvdb::Sites;

async fn references(engine: &YouTubeEngine, ids: &identity::Identity) -> Result<Option<Sites>> {
    if let Some(id) = ids.get("P4835") {
        let Some(sites) = tvdb::sites(engine, id).await? else {
            return Ok(None);
        };
        for (property, link, prefix) in [
            ("P345", &sites.imdb, "https://www.imdb.com/title/"),
            ("P4983", &sites.tmdb, "https://www.themoviedb.org/tv/"),
        ] {
            if let (Some(expected), Some(url)) = (ids.get(property), link) {
                if url.trim_end_matches('/').strip_prefix(prefix) != Some(expected.as_str()) {
                    return Err(conflict());
                }
            }
        }
        return Ok(Some(sites));
    }
    let Some(id) = ids
        .get("P8600")
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|n| *n > 0)
    else {
        return Ok(None);
    };
    let origin = "https://api.tvmaze.com";
    #[cfg(test)]
    let origin = engine.test_api_base.as_deref().unwrap_or(origin);
    let unavailable = || MonarrError::Network("TVMaze series lookup failed".into());
    let response = engine
        .http
        .get(format!("{origin}/shows/{id}"))
        .timeout(Duration::from_secs(3))
        .send()
        .await
        .map_err(|_| unavailable())?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if response.status() != reqwest::StatusCode::OK {
        return Err(unavailable());
    }
    let record: Value = monarr_kernel::http::read_bounded_json(response, 256 * 1024).await?;
    let imdb = &record["externals"]["imdb"];
    if record["id"].as_u64() != Some(id)
        || ids
            .get("P345")
            .is_some_and(|expected| !imdb.is_null() && imdb != expected.as_str())
    {
        return Err(conflict());
    }
    Ok(Some(Sites {
        website: record["officialSite"].as_str().map(str::to_owned),
        ..Default::default()
    }))
}

// Compare publisher-provided URLs as identifiers only. Never request a URL
// from either provider, follow short links, or match using a host suffix.
fn site(raw: &str) -> Option<url::Url> {
    if raw.len() > 2048
        || raw.contains(['?', '#', '@', '\\'])
        || raw.chars().any(char::is_whitespace)
    {
        return None;
    }
    let url = url::Url::parse(raw).ok()?;
    let host = url.domain()?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !host.contains('.')
        || matches!(
            host.strip_prefix("www.").unwrap_or(host),
            "youtube.com"
                | "youtu.be"
                | "facebook.com"
                | "instagram.com"
                | "tiktok.com"
                | "bit.ly"
                | "x.com"
        )
    {
        return None;
    }
    Some(url)
}

fn facebook(url: &str) -> Option<&str> {
    let name = url
        .strip_prefix("https://www.facebook.com/")
        .or_else(|| url.strip_prefix("https://facebook.com/"))?;
    let name = name.strip_suffix('/').unwrap_or(name);
    ((1..=100).contains(&name.len())
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.')
        && name.bytes().any(|b| b.is_ascii_alphanumeric()))
    .then_some(name)
}

fn anchored(page: &Value, id: &str, sites: &Sites) -> Result<bool> {
    if let Some(official) = &sites.channel_id {
        return if official == id {
            Ok(true)
        } else {
            Err(conflict())
        };
    }
    let entity = page.pointer("/microformat/microformatDataRenderer/channelProfileMicroformatDetails/profilePage/mainEntity");
    let links = if let Some(profile) = entity {
        if profile["url"] != format!("https://www.youtube.com/channel/{id}") {
            return Err(conflict());
        }
        profile["sameAs"].as_array().map_or(&[][..], Vec::as_slice)
    } else {
        &[]
    };
    let mut matched = false;
    if let Some(url) = &sites.facebook {
        let expected = facebook(url).ok_or_else(conflict)?;
        let profile = &page["metadata"]["channelMetadataRenderer"]["facebookProfileId"];
        for username in profile
            .as_str()
            .into_iter()
            .chain(links.iter().filter_map(Value::as_str).filter_map(facebook))
        {
            if !username.eq_ignore_ascii_case(expected) {
                return Err(conflict());
            }
            matched = true;
        }
    }
    if let Some(website) = sites.website.as_deref().and_then(site) {
        matched |= links
            .iter()
            .filter_map(Value::as_str)
            .filter_map(site)
            .any(|link| link == website);
    }
    Ok(matched)
}

// Only a publisher's curated channel shelf on the selected Home tab counts.
// Recommendations, collaborative videos, descriptions and sidebars do not.
fn features(page: &Value, id: &str) -> bool {
    let mut tabs = page
        .pointer("/contents/twoColumnBrowseResultsRenderer/tabs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|t| t.get("tabRenderer"))
        .filter(|t| t["selected"] == true);
    let Some(home) = tabs.next() else {
        return false;
    };
    if tabs.next().is_some() || home["title"] != "Home" {
        return false;
    }
    home.pointer("/content/sectionListRenderer/contents")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|s| s.pointer("/itemSectionRenderer/contents")?.as_array())
        .flatten()
        .filter_map(|s| {
            s.pointer("/shelfRenderer/content/horizontalListRenderer/items")?
                .as_array()
        })
        .flatten()
        .filter_map(|item| item.get("gridChannelRenderer"))
        .any(|channel| {
            channel["channelId"] == id
                && channel["navigationEndpoint"]["browseEndpoint"]["browseId"] == id
        })
}

fn localized_anchor<'a>(selected: &Candidate, rows: &'a [Candidate]) -> Option<&'a Candidate> {
    let label = channel_name(&selected.label);
    if label.is_empty() || selected.lang.is_empty() || selected.name.is_empty() {
        return None;
    }
    let mut matches = rows.iter().filter(|other| {
        other.id != selected.id
            && other.label == selected.label
            && !other.lang.is_empty()
            && other.lang != selected.lang
            && channel_name(&other.name) == label
    });
    let anchor = matches.next()?;
    matches.next().is_none().then_some(anchor)
}

async fn verified(
    engine: &YouTubeEngine,
    candidate: &Candidate,
) -> Result<Option<(String, Value)>> {
    let expected = channel_name(if candidate.name.is_empty() {
        &candidate.label
    } else {
        &candidate.name
    });
    if expected.is_empty() {
        return Ok(None);
    }
    Ok(youtube_native_extractor::verified_channel_page(
        &engine.http,
        &candidate.id,
        engine.discovery_test_base(),
    )
    .await?
    .filter(|(channel, _)| channel_name(&channel.title) == expected)
    .map(|(channel, page)| (channel.title, page)))
}

pub(super) async fn corroborate(
    engine: &YouTubeEngine,
    ids: &identity::Identity,
    selected: &Candidate,
    rows: &[Candidate],
) -> Result<Option<String>> {
    tokio::time::timeout(Duration::from_secs(9), async {
        let _permit = engine
            .discovery
            .permits
            .acquire()
            .await
            .expect("discovery pool is never closed");
        let Some(sites) = references(engine, ids).await? else {
            return Ok(None);
        };
        if let Some(id) = &sites.channel_id {
            if id != &selected.id {
                return Err(conflict());
            }
        } else if sites.facebook.is_none() && sites.website.is_none() {
            return Ok(None);
        }
        let Some((title, page)) = verified(engine, selected).await? else {
            return Ok(None);
        };
        if anchored(&page, &selected.id, &sites)? {
            return Ok(Some(title));
        }
        let Some(anchor) = localized_anchor(selected, rows) else {
            return Ok(None);
        };
        if !features(&page, &anchor.id) {
            return Ok(None);
        }
        drop(page);
        let Some((_, other)) = verified(engine, anchor).await? else {
            return Ok(None);
        };
        Ok(
            (anchored(&other, &anchor.id, &sites)? && features(&other, &selected.id))
                .then_some(title),
        )
    })
    .await
    .map_err(|_| MonarrError::Network("Channel cross-check timed out.".into()))?
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "UC1234567890abcdefghi-_J";
    const B: &str = "UC1234567890abcdefghi-_K";

    fn profile(id: &str, link: &str) -> Value {
        json!({"microformat":{"microformatDataRenderer":{"channelProfileMicroformatDetails":{
            "profilePage":{"mainEntity":{
                "url":format!("https://www.youtube.com/channel/{id}"),"sameAs":[link]
            }}
        }}}})
    }

    #[test]
    fn publisher_links_must_match_the_bound_profile_and_series() {
        let mut sites = Sites {
            website: Some("https://show.example/series".into()),
            facebook: Some("https://www.facebook.com/Show".into()),
            ..Sites::default()
        };
        assert!(anchored(&profile(A, "https://show.example/series"), A, &sites).unwrap());
        for other in [
            "https://show.example/another",
            "https://show.example.evil/series",
            "https://show.example@evil.test/series",
            "https://www.facebook.com.evil/Show",
            "https://www.facebook.com/Show/posts/1",
        ] {
            assert!(!anchored(&profile(A, other), A, &sites).unwrap());
        }
        assert!(anchored(&profile(B, "https://show.example/series"), A, &sites).is_err());
        let mut page = json!({"metadata":{"channelMetadataRenderer":{"facebookProfileId":"Show"}}});
        assert!(anchored(&page, A, &sites).unwrap());
        sites.channel_id = Some(B.into());
        assert!(anchored(&page, A, &sites).is_err());
        assert!(anchored(&page, B, &sites).unwrap());
        sites.channel_id = None;
        page["metadata"]["channelMetadataRenderer"]["facebookProfileId"] = json!("OtherShow");
        assert!(anchored(&page, A, &sites).is_err());
    }

    #[test]
    fn localization_requires_a_unique_peer_and_a_curated_home_shelf() {
        let peer = Candidate {
            id: A.into(),
            label: "Show".into(),
            name: "Show Official".into(),
            lang: "en".into(),
            ..Default::default()
        };
        let localized = Candidate {
            id: B.into(),
            label: "Show".into(),
            name: "Série".into(),
            lang: "fr".into(),
            ..Default::default()
        };
        assert_eq!(
            localized_anchor(&localized, std::slice::from_ref(&peer)),
            Some(&peer)
        );
        let competing = Candidate {
            id: "UC1234567890abcdefghi-_L".into(),
            lang: "de".into(),
            ..peer.clone()
        };
        assert!(localized_anchor(&localized, &[peer, competing]).is_none());

        let page = |selected: bool, channel_id: &str, browse_id: &str| {
            let item = json!({"gridChannelRenderer":{"channelId":channel_id,
                "navigationEndpoint":{"browseEndpoint":{"browseId":browse_id}}
            }});
            let shelf =
                json!({"shelfRenderer":{"content":{"horizontalListRenderer":{"items":[item]}}}});
            let tab = json!({"tabRenderer":{"selected":selected,"title":"Home",
                "content":{"sectionListRenderer":{"contents":[{"itemSectionRenderer":{"contents":[shelf]}}]}}
            }});
            json!({"contents":{"twoColumnBrowseResultsRenderer":{"tabs":[tab]}}})
        };
        assert!(features(&page(true, A, A), A));
        assert!(!features(&page(false, A, A), A));
        assert!(!features(&page(true, A, B), A));
        assert!(!features(
            &json!({"gridChannelRenderer":{"channelId":A}}),
            A
        ));
    }
}
