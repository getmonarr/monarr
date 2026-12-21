//! TheTVDB's public series record can supply a missing publisher reference.
//! Its network, description, trailers and arbitrary outbound links cannot.
use super::*;

const ORIGIN: &str = "https://thetvdb.com";

// The dereferrer issues one redirect. Rebuild the URL from a single slug,
// never pass the untrusted Location header through to the HTTP client.
fn series_url(location: &str) -> Option<String> {
    let path = location.strip_prefix(ORIGIN).unwrap_or(location);
    let slug = path.strip_prefix("/series/")?;
    (!slug.is_empty()
        && slug.len() <= 256
        && slug
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c)))
    .then(|| format!("{ORIGIN}/series/{slug}"))
}

#[derive(Debug, PartialEq)]
enum Reference<'a> {
    Channel(&'a str),
    Handle(&'a str),
}

#[derive(Default, Debug)]
pub(super) struct Sites {
    pub channel_id: Option<String>,
    pub facebook: Option<String>,
    pub website: Option<String>,
    pub imdb: Option<String>,
    pub tmdb: Option<String>,
}

fn parse<'a>(html: &'a str, tvdb_id: &str) -> Option<(Sites, Option<Reference<'a>>)> {
    // Accept only the known structured list. A template change should
    // produce no match rather than widening the scope of the search.
    let marker = r#"<div class="block" id="series_basic_info">"#;
    let (_, block) = html.split_once(marker)?;
    if block.contains(marker) {
        return None;
    }
    let list = block
        .trim_start()
        .strip_prefix(r#"<ul class="list-group">"#)?
        .split_once("</ul>")?
        .0;
    let mut rows = list.trim().strip_suffix("</li>")?.split("</li>");
    let row = r#"<li class="list-group-item clearfix">"#;
    let id = rows
        .next()?
        .trim()
        .strip_prefix(row)?
        .trim()
        .strip_prefix("<strong>TheTVDB.com Series ID</strong>")?
        .trim();
    if id != format!("<span>{tvdb_id}</span>") || list.matches("TheTVDB.com Series ID").count() != 1
    {
        return None;
    }
    let mut links = Sites::default();
    let mut youtube = None;
    let mut seen_sites = false;
    for item in rows {
        let body = item.trim().strip_prefix(row)?.trim();
        let Some(sites) = body.strip_prefix("<strong>On Other Sites</strong>") else {
            continue;
        };
        if seen_sites {
            return None;
        }
        seen_sites = true;
        for entry in sites.trim().strip_suffix("</span>")?.split("</span>") {
            let (url, name) = entry
                .trim()
                .strip_prefix(r#"<span><a href=""#)?
                .strip_suffix("</a>")?
                .split_once(r#"">"#)?;
            if url.contains(['"', '<', '>']) || name.contains(['<', '>']) {
                return None;
            }
            let slot = match name.to_ascii_lowercase().as_str() {
                "youtube" => {
                    if youtube.replace(reference(url)?).is_some() {
                        return None;
                    }
                    continue;
                }
                "facebook" => &mut links.facebook,
                "official website" => &mut links.website,
                "imdb" => &mut links.imdb,
                "themoviedb.com" => &mut links.tmdb,
                _ => continue,
            };
            if url.len() > 2048 || slot.replace(url.to_owned()).is_some() {
                return None;
            }
        }
    }
    Some((links, youtube))
}

fn reference(href: &str) -> Option<Reference<'_>> {
    let path = href.strip_prefix("https://www.youtube.com/")?;
    if let Some(id) = path.strip_prefix("channel/") {
        return is_valid_channel_id(id).then_some(Reference::Channel(id));
    }
    // TVDB formats some handles as /c/@name.
    let handle = path.strip_prefix("c/").unwrap_or(path).strip_prefix('@')?;
    ((3..=30).contains(&handle.len())
        && handle
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-._".contains(&c)))
    .then_some(Reference::Handle(handle))
}

pub(super) async fn channel(engine: &YouTubeEngine, tvdb_id: &str) -> Result<Option<String>> {
    Ok(sites(engine, tvdb_id).await?.and_then(|s| s.channel_id))
}

pub(super) async fn sites(engine: &YouTubeEngine, tvdb_id: &str) -> Result<Option<Sites>> {
    if !(1..=10).contains(&tvdb_id.len())
        || tvdb_id.starts_with('0')
        || !tvdb_id.bytes().all(|c| c.is_ascii_digit())
    {
        return Ok(None);
    }
    let get = |url: String| {
        #[cfg(test)]
        let url = match &engine.test_api_base {
            Some(base) => url.replacen(ORIGIN, base, 1),
            None => url,
        };
        engine.http.get(url).timeout(Duration::from_secs(3)).send()
    };
    let unavailable = |_| MonarrError::Network("TheTVDB series lookup failed".into());
    let mut response = get(format!("{ORIGIN}/dereferrer/series/{tvdb_id}"))
        .await
        .map_err(unavailable)?;
    if response.status().is_redirection() {
        let Some(url) = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
            .and_then(series_url)
        else {
            return Ok(None);
        };
        response = get(url).await.map_err(unavailable)?;
    }
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if response.status() != reqwest::StatusCode::OK {
        return Err(MonarrError::Network(format!(
            "TheTVDB returned {}",
            response.status()
        )));
    }
    let bytes = monarr_kernel::http::read_bounded_bytes(response, MAX_HTML_BODY_BYTES).await?;
    let Some((mut links, youtube)) = std::str::from_utf8(&bytes)
        .ok()
        .and_then(|html| parse(html, tvdb_id))
    else {
        return Ok(None);
    };
    links.channel_id = match youtube {
        Some(Reference::Channel(id)) => Some(id.to_owned()),
        Some(Reference::Handle(name)) => {
            let url = format!("https://www.youtube.com/@{name}");
            let Some((id, _)) = tokio::time::timeout(
                Duration::from_secs(3),
                youtube_native_extractor::resolve_channel_innertube_at(
                    &engine.http,
                    &url,
                    engine.discovery_test_base(),
                ),
            )
            .await
            .map_err(|_| MonarrError::Network("YouTube handle lookup timed out".into()))??
            .filter(|(id, _)| is_valid_channel_id(id)) else {
                // Never downgrade an unresolvable direct link to a social match.
                return Ok(None);
            };
            Some(id)
        }
        None => None,
    };
    Ok(Some(links))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_series_redirect_is_followed() {
        let url = "https://thetvdb.com/series/test-series";
        assert_eq!(series_url(url).as_deref(), Some(url));
        assert_eq!(series_url("/series/test-series").as_deref(), Some(url));
        for bad in [
            "http://thetvdb.com/series/a",
            "https://thetvdb.com.evil/series/a",
            "//evil/series/a",
            "/series/../bad",
            "/series/a?b",
            "/series/a%2fb",
        ] {
            assert!(series_url(bad).is_none());
        }
    }

    #[test]
    fn requires_a_single_structured_channel_for_the_requested_series() {
        fn reference<'a>(html: &'a str, id: &str) -> Option<Reference<'a>> {
            parse(html, id)?.1
        }
        let page = r#"<div class="block" id="series_basic_info"><ul class="list-group">
            <li class="list-group-item clearfix"><strong>TheTVDB.com Series ID</strong>
            <span>123</span></li>
            <li class="list-group-item clearfix"><strong>Network</strong>
            <span><a href="/companies/youtube">YouTube</a></span></li>
            <li class="list-group-item clearfix"><strong>On Other Sites</strong>
            <span><a href="https://example.org/">Official Website</a></span>
            <span><a href="https://www.youtube.com/c/@example">Youtube</a></span></li>
            </ul></div>"#;
        assert_eq!(reference(page, "123"), Some(Reference::Handle("example")));
        let social = page.replace(
            "https://www.youtube.com/c/@example\">Youtube",
            "https://www.facebook.com/Show\">Facebook",
        );
        let (sites, direct) = parse(&social, "123").unwrap();
        assert!(direct.is_none());
        assert_eq!(
            sites.facebook.as_deref(),
            Some("https://www.facebook.com/Show")
        );
        assert_eq!(sites.website.as_deref(), Some("https://example.org/"));
        assert!(parse(&social.replace("Official Website", "Facebook"), "123").is_none());
        assert!(parse(&page.replace("c/@example", "channel/UCbad"), "123").is_none());
        let id = "UC1234567890abcdefghi-_J";
        assert_eq!(
            reference(&page.replace("c/@example", &format!("channel/{id}")), "123"),
            Some(Reference::Channel(id))
        );
        assert_eq!(reference(page, "124"), None);
        for forged in [
            page.replace("On Other Sites", "Overview"),
            page.replace("youtube.com/", "youtube.com.evil/"),
            page.replace("c/@example", "channel/UCbad"),
            page.replace("c/@example", "@example/videos"),
            page.replace("</ul>", r#"<li class="list-group-item clearfix"><strong>On Other Sites</strong><span><a href="https://www.youtube.com/@second">Youtube</a></span></li></ul>"#),
        ] {
            assert_eq!(reference(&forged, "123"), None);
        }
    }
}
