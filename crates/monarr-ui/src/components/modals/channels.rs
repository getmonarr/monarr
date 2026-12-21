use super::*;

fn link_form(app: AppState, item_id: &str, linked: Vec<String>) -> AnyView {
    let path = StoredValue::new(crate::api::fmt_wrap(
        "/api/v1/library/",
        &url_encode(item_id),
        "/external-ids",
    ));
    let linked = StoredValue::new(linked);
    let input = dom::sig_str("");
    let busy = dom::sig_bool(false);
    let duplicate = move |id: &str| linked.with_value(|ids| ids.iter().any(|v| v == id));
    let submit = move || {
        let value = input.get_untracked();
        let Some(id) = channel_input_id(&value) else {
            return;
        };
        if busy.get_untracked() || duplicate(id) {
            return;
        }
        spawn_req_cb(
            app,
            "POST",
            path.get_value(),
            Some(json!({"scheme": "youtube_channel", "value": id})),
            Some(busy),
            "Could not link channel",
            Box::new(move |_| {
                app.toast("ok", "Official channel linked");
                app.trigger_refresh();
            }),
        );
    };
    let controls = dom::el(
        "flex wrap",
        vec![
            dom::input_aria(
                "text",
                "f-240 sensitive-text",
                "Channel ID (UC…) or channel URL",
                "Official YouTube channel ID or URL",
                input,
                Some(Box::new(submit)),
            ),
            dom::btn_busy_dis(
                "btn sm",
                "Link channel",
                "Linking…",
                Box::new(move || busy.get()),
                Box::new(move || {
                    busy.get() || input.with(|s| channel_input_id(s).is_none_or(duplicate))
                }),
                Box::new(submit),
            ),
        ],
    );
    let hint = dom::dyn_v(move || {
        let value = input.get();
        let message = match channel_input_id(&value) {
            Some(id) if duplicate(id) => "This channel is already linked.",
            None if !value.trim().is_empty() => {
                "Use the 24-character ID starting with UC or the full youtube.com/channel/ URL."
            }
            _ => return dom::empty(),
        };
        div_role("field-hint", "status", vec![dom::text(message)])
    });
    vec![controls, hint].into_any()
}

fn is_tv(data: &Value) -> bool {
    video_kind(s_field(&data["item"], &["kind"])) == Some("tv")
}

pub(super) fn discovered(data: &Value) -> Option<&str> {
    if !is_tv(data) || !data["official_youtube_channels"].as_array()?.is_empty() {
        return None;
    }
    data["discovered_youtube_channel"]
        .as_str()
        .filter(|id| valid_channel_id(id))
}

pub(super) fn panel(app: AppState, item_id: &str, data: &Value) -> AnyView {
    let channels = &data["official_youtube_channels"];
    let automation = &data["youtube_automation"];
    if !channels.is_array() && !automation.is_object() {
        return dom::empty();
    }
    let mut summary = vec![dom::icon(IconKind::Youtube, 18)];
    let mut rows = Vec::new();
    if automation.is_object() {
        let (tone, label) = match s_field(automation, &["state"]) {
            "matching" => ("info", "Checking local files"),
            "needs_channel" => ("warn", "Channel required"),
            "paused" => ("warn", "Paused"),
            "ready" => ("ok", "Ready"),
            "searching" => ("info", "Searching"),
            "downloading" => ("accent", "Downloading"),
            "waiting" => ("info", "Waiting"),
            "error" => ("danger", "Download issue"),
            "current" => ("ok", "Up to date"),
            _ => ("info", "Status unavailable"),
        };
        summary.push(dom::strong_t("YouTube downloads".into()));
        summary.push(dom::status_badge(tone, label.into()));
        let unmatched = i_field(automation, &["unmatched_files"]);
        if unmatched > 0 {
            summary.push(dom::span_t(
                "field-hint",
                if unmatched == 1 {
                    "1 unmatched video".into()
                } else {
                    format!("{unmatched} unmatched videos")
                },
            ));
        }
        let message = s_field(automation, &["message"]).trim();
        if !message.is_empty() {
            rows.push(dom::p_t("sensitive-text brk-word", message.into()));
        }
    }
    // An absent list means the server did not enable linking for this title.
    if let Some(channels) = channels.as_array() {
        let linked: Vec<_> = channels
            .iter()
            .filter_map(Value::as_str)
            .filter(|id| valid_channel_id(id))
            .map(str::to_owned)
            .collect();
        let found = discovered(data);
        let heading = if found.is_some() {
            "YouTube channel found automatically".into()
        } else if linked.is_empty() && is_tv(data) {
            "YouTube channel lookup".into()
        } else if linked.is_empty() {
            "Link an official YouTube channel".into()
        } else {
            format!("Official YouTube channels ({})", linked.len())
        };
        if automation.is_object() {
            rows.push(dom::strong_t(heading));
        } else {
            summary.push(dom::strong_t(heading));
        }
        let hint = if is_tv(data) {
            "Monarr looks up the official channel during YouTube searches. Your links take priority and make YouTube the source for this series. With automation enabled, Monarr checks local files first, then downloads missing and new monitored episodes from linked channels. Only link channels you’ve verified."
        } else {
            "Only link channels confirmed by the creator. Monarr limits YouTube searches and downloads for this title to linked channels."
        };
        rows.push(dom::p_t("field-hint", hint.into()));
        for id in found.into_iter().chain(linked.iter().map(String::as_str)) {
            rows.push(dom::el(
                "flex wrap",
                vec![
                    dom::span_t("mono sensitive-text brk-word", id.to_owned()),
                    dom::ext_link(
                        "btn xs",
                        format!("https://www.youtube.com/channel/{id}"),
                        "View channel",
                    ),
                ],
            ));
        }
        rows.push(link_form(app, item_id, linked));
    }
    if rows.is_empty() {
        return dom::el("item-source flex wrap", summary);
    }
    dom::details_box(
        "item-source",
        "flex wrap",
        summary.into_any(),
        vec![dom::el("stack", rows)],
    )
}

#[test]
fn discovery_only_applies_to_tv_without_a_manual_link() {
    let id = "UC1234567890abcdefghi-_J";
    let mut data = json!({
        "item": {"kind": "tv"},
        "official_youtube_channels": [],
        "discovered_youtube_channel": id
    });
    assert_eq!(discovered(&data), Some(id));
    data["official_youtube_channels"] = json!(["UC1234567890abcdefghi-_K"]);
    assert_eq!(discovered(&data), None);
    data["official_youtube_channels"] = json!([]);
    data["item"]["kind"] = json!("movie");
    assert_eq!(discovered(&data), None);
}
