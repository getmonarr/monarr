//! What a library item is and how it opens. Dialogs, Activity and the calendar
//! share these, so they stay in the startup file while Library loads on demand.
use crate::api::{b_field, s_field};
use crate::components::dom::empty;
use crate::json_lite::Value;
use crate::state::AppState;
use leptos::prelude::*;

pub(crate) fn path_has_yt(p: &str) -> bool {
    p.contains("/youtube/")
        || p.contains("\\youtube\\")
        || p.split(['/', '\\'])
            .any(|seg| seg.eq_ignore_ascii_case("youtube") || seg.eq_ignore_ascii_case("yt"))
}

pub(crate) fn item_is_podcast(it: &Value) -> bool {
    let k = s_field(it, &["kind", "media_kind"]);
    let ft = it
        .get("metadata_json")
        .and_then(|m| m.get("feed_type"))
        .and_then(Value::as_str)
        .unwrap_or("");
    k.eq_ignore_ascii_case("podcast") || ft.eq_ignore_ascii_case("podcast")
}

pub(crate) fn youtube_network(name: &str) -> bool {
    let name = name.trim();
    name.eq_ignore_ascii_case("youtube") || name.eq_ignore_ascii_case("youtube premium")
}

pub(crate) fn item_is_youtube(it: &Value) -> bool {
    let k = s_field(it, &["kind", "media_kind"]);
    let meta = it.get("metadata_json");
    let explicit = k.eq_ignore_ascii_case("youtube")
        || b_field(it, &["is_youtube"])
        || meta.is_some_and(|m| b_field(m, &["is_youtube"]))
        || youtube_network(s_field(it, &["network"]))
        || meta.is_some_and(|m| youtube_network(s_field(m, &["network"])))
        || path_has_yt(s_field(it, &["root_path"]))
        || meta.is_some_and(|m| path_has_yt(s_field(m, &["root_folder_path"])));
    explicit || (k.eq_ignore_ascii_case("channel_feed") && !item_is_podcast(it))
}

pub(crate) fn canonical_media_kind(raw: &str) -> String {
    let k = raw.trim().to_ascii_lowercase();
    match k.as_str() {
        "tv" | "series" | "show" | "shows" => "tv".to_string(),
        "movie" | "movies" | "film" | "films" => "movie".to_string(),
        "music" | "album" | "artist" | "audio" => "music".to_string(),
        "book" | "books" | "ebook" | "ebooks" => "book".to_string(),
        "audiobook" | "audiobooks" => "audiobook".to_string(),
        "comic" | "comics" => "comic".to_string(),
        "manga" => "manga".to_string(),
        "subtitle" | "subtitles" | "sub" => "subtitle".to_string(),
        "channel_feed" | "channel-feed" | "feed" | "feeds" => "channel_feed".to_string(),
        "live_channel" | "live-channel" | "live_tv" | "live-tv" | "iptv" => {
            "live_channel".to_string()
        }
        "adult" | "xxx" => "adult".to_string(),
        _ => k,
    }
}

pub(crate) fn canonical_item_kind(it: &Value) -> String {
    if item_is_youtube(it) {
        return "youtube".to_string();
    }
    if item_is_podcast(it) {
        return "podcast".to_string();
    }
    canonical_media_kind(s_field(it, &["kind", "media_kind"]))
}

pub(crate) fn kind_badge_spec(it: &Value) -> (&'static str, &'static str) {
    match canonical_item_kind(it).as_str() {
        "youtube" => ("badge danger", "YouTube"),
        "podcast" => ("badge violet", "Podcast"),
        "tv" => ("badge info", "TV"),
        "movie" => ("badge ok", "Movie"),
        "channel_feed" => ("badge accent", "Feed"),
        "music" => ("badge accent", "Music"),
        "book" => ("badge warn", "Book"),
        "audiobook" => ("badge violet", "Audiobook"),
        "comic" => ("badge info", "Comic"),
        "manga" => ("badge danger", "Manga"),
        "live_channel" => ("badge accent", "Live TV"),
        "subtitle" => ("badge", "Subtitle"),
        _ => ("badge", "Media"),
    }
}

pub(crate) fn item_play_action(media_server_active: bool, item: &Value) -> Option<&'static str> {
    let file = s_field(item, &["media_file_id"]);
    if !media_server_active
        || (file.is_empty()
            && !matches!(
                s_field(item, &["status"]),
                "available" | "partial" | "partially_available"
            ))
    {
        return None;
    }
    if matches!(canonical_item_kind(item).as_str(), "comic" | "manga") {
        Some("read")
    } else {
        Some("play")
    }
}

pub(crate) fn play_button(app: AppState, item: &Value) -> AnyView {
    let Some(action) = item_play_action(app.module_active("media-server"), item) else {
        return empty();
    };
    let id = s_field(item, &["id", "video_id"]).to_owned();
    let file = s_field(item, &["media_file_id"]).to_owned();
    if action == "read" {
        view! {
            <button type="button" class="btn xs primary" data-read=id data-file=file>"Read"</button>
        }
        .into_any()
    } else {
        view! {
            <button type="button" class="btn xs primary" data-play=id data-file=file>"Play"</button>
        }
        .into_any()
    }
}

pub fn valid_imdb_id(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.len() >= 4 && t.starts_with("tt") && t[2..].bytes().all(|b| b.is_ascii_digit()) {
        Some(t.to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json_lite::json;

    #[test]
    fn play_button_uses_read_for_comics_and_manga_when_media_server_active() {
        let comic = json!({ "id": "c-1", "kind": "comics", "status": "available" });
        let manga = json!({ "id": "m-1", "kind": "manga", "media_file_id": "mf-9" });
        let movie = json!({ "id": "v-1", "kind": "movie", "status": "available" });
        let unavailable_comic = json!({ "id": "c-2", "kind": "comic", "status": "missing" });

        assert_eq!(item_play_action(true, &comic), Some("read"));
        assert_eq!(item_play_action(true, &manga), Some("read"));
        assert_eq!(item_play_action(true, &movie), Some("play"));
        assert_eq!(item_play_action(true, &unavailable_comic), None);
        assert_eq!(item_play_action(false, &comic), None);
        assert_eq!(item_play_action(false, &manga), None);
    }
}
