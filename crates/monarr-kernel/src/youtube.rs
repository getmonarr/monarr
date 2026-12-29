//! Bounded public player and caption requests shared by feeds and subtitle jobs.
use serde_json::Value;

// Restrict both requests to the video selected by the user. Never persist signed URLs.
async fn youtube_bytes(
    client: &reqwest::Client,
    url: reqwest::Url,
    limit: usize,
) -> Option<Vec<u8>> {
    read_response(client.get(url), limit).await
}

async fn read_response(request: reqwest::RequestBuilder, limit: usize) -> Option<Vec<u8>> {
    let mut response = request.send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if chunk.len() > limit - body.len() {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(body)
}

pub async fn watch_player(id: &str) -> Option<(reqwest::Client, Value)> {
    watch_player_with_cookie(id, None).await
}

/// The cookie is scoped to a single watch request, never to the shared client,
/// redirect destinations, caption URLs, media URLs or artwork.
pub async fn watch_player_with_cookie(
    id: &str,
    cookie: Option<&str>,
) -> Option<(reqwest::Client, Value)> {
    if id.len() != 11
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    {
        return None;
    }
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .ok()?;
    let mut request = client
        .get(format!("https://www.youtube.com/watch?v={id}"))
        .header(reqwest::header::USER_AGENT, "Mozilla/5.0");
    if let Some(raw) = cookie {
        let mut value = reqwest::header::HeaderValue::from_str(raw).ok()?;
        value.set_sensitive(true);
        request = request.header(reqwest::header::COOKIE, value);
    }
    let page = read_response(request, 8 * 1024 * 1024).await?;
    Some((client, parse_player(&page, id)?))
}

fn parse_player(page: &[u8], id: &str) -> Option<Value> {
    // Read data literals only. Never evaluate script from a provider.
    let page = std::str::from_utf8(page).ok()?;
    let player = [
        "var ytInitialPlayerResponse",
        "window[\"ytInitialPlayerResponse\"]",
        "window['ytInitialPlayerResponse']",
        "window.ytInitialPlayerResponse",
        "let ytInitialPlayerResponse",
        "const ytInitialPlayerResponse",
    ]
    .iter()
    .find_map(|key| {
        let (_, tail) = page.split_once(key)?;
        let rhs = tail.trim_start().strip_prefix('=')?.trim_start();
        if let Some(raw) = rhs.strip_prefix("JSON.parse(") {
            let mut decoder = serde_json::Deserializer::from_str(raw).into_iter::<String>();
            let encoded = decoder.next()?.ok()?;
            if !raw[decoder.byte_offset()..].trim_start().starts_with(')') {
                return None;
            }
            serde_json::from_str::<Value>(&encoded).ok()
        } else {
            serde_json::Deserializer::from_str(rhs)
                .into_iter::<Value>()
                .next()?
                .ok()
        }
    })?;
    if player["videoDetails"]["videoId"] != id || player["playabilityStatus"]["status"] != "OK" {
        return None;
    }
    Some(player)
}

pub async fn native_tracks(
    id: &str,
) -> Option<(reqwest::Client, Vec<(String, bool, reqwest::Url)>)> {
    let (client, player) = watch_player(id).await?;
    Some((client, tracks_from_player(id, &player)?))
}

pub fn tracks_from_player(id: &str, player: &Value) -> Option<Vec<(String, bool, reqwest::Url)>> {
    if player["videoDetails"]["videoId"] != id || player["playabilityStatus"]["status"] != "OK" {
        return None;
    }
    let tracks = player["captions"]["playerCaptionsTracklistRenderer"]["captionTracks"]
        .as_array()?
        .iter()
        .filter_map(|track| {
            let lang = track["languageCode"].as_str()?;
            if !(2..=16).contains(&lang.len())
                || !lang.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
            {
                return None;
            }
            let mut url = reqwest::Url::parse(track["baseUrl"].as_str()?).ok()?;
            if url.scheme() != "https"
                || url.host_str() != Some("www.youtube.com")
                || url.path() != "/api/timedtext"
                || url.port().is_some()
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return None;
            }
            let mut ids = url.query_pairs().filter(|(k, _)| k == "v");
            if ids.next()?.1 != id || ids.next().is_some() {
                return None;
            }
            drop(ids);
            url.query_pairs_mut().append_pair("fmt", "vtt");
            Some((lang.to_owned(), track["kind"] == "asr", url))
        })
        .collect::<Vec<_>>();
    (!tracks.is_empty()).then_some(tracks)
}

pub async fn native_caption(id: &str, lang: &str, auto: bool) -> Option<Vec<u8>> {
    let (client, tracks) = native_tracks(id).await?;
    read_caption(&client, &tracks, lang, auto).await
}

pub async fn read_caption(
    client: &reqwest::Client,
    tracks: &[(String, bool, reqwest::Url)],
    lang: &str,
    auto: bool,
) -> Option<Vec<u8>> {
    let (_, _, url) = tracks
        .into_iter()
        .find(|(l, a, _)| l.eq_ignore_ascii_case(lang) && *a == auto)?;
    if url.scheme() != "https"
        || url.host_str() != Some("www.youtube.com")
        || url.path() != "/api/timedtext"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let body = youtube_bytes(client, url.clone(), 4194304).await?;
    let text = std::str::from_utf8(&body).ok()?;
    (text.trim_start_matches('\u{feff}').starts_with("WEBVTT") && text.contains(" --> "))
        .then_some(body)
}

#[cfg(test)]
mod tests {
    #[test]
    fn watch_data_literals_without_javascript() {
        let player = serde_json::json!({"videoDetails":{"videoId":"abcd1234567"},"playabilityStatus":{"status":"OK"}});
        let body = format!(
            "window['ytInitialPlayerResponse']=JSON.parse({});",
            serde_json::to_string(&player.to_string()).unwrap()
        );
        assert_eq!(
            super::parse_player(body.as_bytes(), "abcd1234567"),
            Some(player)
        );
        assert!(
            super::parse_player(b"var ytInitialPlayerResponse = compute();", "abcd1234567")
                .is_none()
        );
    }

    #[test]
    fn native_watch_page_checks_video_identity_and_availability() {
        let page = br#"<script>var ytInitialPlayerResponse = {"videoDetails":{"videoId":"abcd1234567"},"playabilityStatus":{"status":"OK"}};</script>"#;
        assert!(super::parse_player(page, "abcd1234567").is_some());
        assert!(super::parse_player(page, "other123456").is_none());
        let unavailable = std::str::from_utf8(page)
            .unwrap()
            .replace("OK", "LOGIN_REQUIRED");
        assert!(super::parse_player(unavailable.as_bytes(), "abcd1234567").is_none());
    }
}
