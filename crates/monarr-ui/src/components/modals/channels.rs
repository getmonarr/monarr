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

pub(super) fn panel(
    app: AppState,
    item_id: &str,
    channels: &Value,
    automation: &Value,
    is_series: bool,
) -> AnyView {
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
        let heading = if linked.is_empty() {
            "Link an official YouTube channel".into()
        } else {
            format!("Official YouTube channels ({})", linked.len())
        };
        if automation.is_object() {
            rows.push(dom::strong_t(heading));
        } else {
            summary.push(dom::strong_t(heading));
        }
        rows.push(dom::p_t("field-hint",
            if is_series {
            "Linking makes YouTube the source for this series. With automation enabled, Monarr checks local files first, then downloads missing and newly released monitored episodes only from linked channels. Use a channel confirmed by the creator."
        } else {
            "Only link channels confirmed by the creator. Monarr limits YouTube searches and downloads for this title to linked channels."
        }.into()));
        for id in &linked {
            rows.push(dom::el(
                "flex wrap",
                vec![
                    dom::span_t("mono sensitive-text brk-word", id.clone()),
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
