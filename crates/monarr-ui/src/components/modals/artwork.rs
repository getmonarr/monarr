use super::*;

#[derive(Debug, Clone)]
struct Choice {
    kind: String,
    source: String,
    reference: String,
    preview: String,
    pinned: bool,
}

fn valid_remote(url: &str) -> bool {
    let Some((domain, path)) = url.strip_prefix("https://").and_then(|s| s.split_once('/')) else {
        return false;
    };
    !path.is_empty()
        && !url.chars().any(char::is_whitespace)
        && matches!(
            domain,
            "image.tmdb.org"
                | "static.tvmaze.com"
                | "artworks.thetvdb.com"
                | "thetvdb.com"
                | "assets.fanart.tv"
        )
}

impl Choice {
    fn parse(row: &Value, kind: &str) -> Option<Self> {
        let preview = s_field(row, &["preview_url"]).trim();
        let source = s_field(row, &["source"]);
        let reference = s_field(row, &["source_ref"]);
        if reference.trim().is_empty()
            || reference.trim() != reference
            || reference.chars().any(char::is_control)
            || s_field(row, &["kind"]) != kind
            || !matches!(kind, "poster" | "fanart")
        {
            return None;
        }
        let signed = preview.starts_with("/api/v1/artwork/")
            && preview.contains("sig=")
            && preview.contains("exp=");
        let valid = match source {
            "plex" | "sidecar" => signed,
            "tmdb" | "tvmaze" | "custom" | "arr_legacy" => {
                valid_remote(reference) && (valid_remote(preview) || signed)
            }
            _ => false,
        };
        valid.then(|| Self {
            kind: kind.to_owned(),
            source: source.to_owned(),
            reference: reference.to_owned(),
            preview: preview.to_owned(),
            pinned: b_field(row, &["pinned"]),
        })
    }

    fn payload(&self) -> Value {
        json!({"kind":self.kind.clone(),"source":self.source.clone(),"source_ref":self.reference.clone()})
    }
}

#[derive(Clone, Copy)]
struct Picker {
    app: AppState,
    id: StoredValue<String>,
    kind: RwSignal<String>,
    reload: RwSignal<u32>,
    busy: RwSignal<bool>,
    error: RwSignal<String>,
    epoch: RwSignal<u64>,
}

impl Picker {
    fn save(self, choice: Option<&Choice>) {
        if self.busy.get_untracked() {
            return;
        }
        let id = self.id.get_value();
        let kind = self.kind.get_untracked();
        let unpin = choice.is_none();
        let payload = choice
            .map(Choice::payload)
            .unwrap_or_else(|| json!({"kind":kind.clone(),"unpin":true}));
        let epoch = self.epoch.get_untracked();
        self.busy.set(true);
        self.error.set(String::new());
        spawn_req_res(
            "POST",
            format!("/api/v1/library/{}/artwork/pin", url_encode(&id)),
            Some(payload),
            Box::new(move |res| {
                if self.epoch.try_get_untracked() != Some(epoch) {
                    return;
                }
                self.busy.set(false);
                match res {
                    Ok(v)
                        if s_field(&v, &["item_id"]) == id
                            && s_field(&v, &["kind"]) == kind
                            && s_field(&v, &["status"])
                                == if unpin { "unpinned" } else { "pinned" } =>
                    {
                        self.app.toast(
                            "ok",
                            if unpin {
                                "Automatic selection restored"
                            } else if kind == "poster" {
                                "Poster pinned"
                            } else {
                                "Background pinned"
                            },
                        );
                        self.app.trigger_refresh();
                    }
                    Ok(_) => self
                        .error
                        .set("The save could not be confirmed. Reload the choices.".into()),
                    Err(e) => self.error.set(e.to_string()),
                }
            }),
        );
    }

    fn card(self, choice: Choice) -> AnyView {
        let ready = RwSignal::new(false);
        let failed = RwSignal::new(false);
        let image = NodeRef::<leptos::html::Img>::new();
        let label = match choice.source.as_str() {
            "sidecar" => "Local file",
            "plex" => "Plex",
            "tmdb" => "TMDB",
            "tvmaze" => "TVmaze",
            _ => "Catalog",
        };
        let button = if choice.pinned {
            "Pinned"
        } else if choice.kind == "poster" {
            "Pin Poster"
        } else {
            "Pin Background"
        };
        let alt = format!(
            "{} {}",
            label,
            if choice.kind == "poster" {
                "poster"
            } else {
                "background"
            }
        );
        let pinned = choice.pinned;
        view!{
            <div class="artwork-option">
                <div class="artwork-preview">
                    <img src=choice.preview.clone() alt=alt node_ref=image referrerpolicy="no-referrer"
                      class="sensitive-text"
                      class:art-failed=move ||failed.get()
                      on:load=move |_|{
                        let ok=image.get_untracked().is_some_and(|img|img.natural_width()>0&&img.natural_height()>0);
                        ready.set(ok);failed.set(!ok);
                      }
                      on:error=move |_|{ready.set(false);failed.set(true);}/>
                    {move|| failed.get().then_some("Preview unavailable")}
                </div>
                <span class="field-hint">{label}</span>
                <button type="button" class="btn sm" disabled=move ||pinned||!ready.get()||self.busy.get()
                    on:click=move |_|if ready.get_untracked(){self.save(Some(&choice))}>{button}</button>
            </div>
        }.into_any()
    }
}

pub(super) fn render(
    app: AppState,
    id: String,
    kind: RwSignal<String>,
    poster: String,
    fanart: String,
) -> AnyView {
    let picker = Picker {
        app,
        id: StoredValue::new(id),
        kind,
        reload: RwSignal::new(0),
        busy: dom::sig_bool(false),
        error: dom::sig_str(""),
        epoch: RwSignal::new(0),
    };
    let results = dom::sig_null();
    let loading = dom::sig_bool(true);
    k::effect(Box::new(move || {
        let kind = kind.get();
        let _retry = picker.reload.get();
        let item = picker.id.get_value();
        picker.epoch.update(|v| *v += 1);
        let epoch = picker.epoch.get_untracked();
        loading.set(true);
        picker.error.set(String::new());
        results.set(Value::Null);
        spawn_req_res(
            "GET",
            format!(
                "/api/v1/library/{}/artwork/candidates?kind={kind}",
                url_encode(&item)
            ),
            None,
            Box::new(move |res| {
                if picker.epoch.try_get_untracked() != Some(epoch) {
                    return;
                }
                loading.set(false);
                match res {
                    Ok(v)
                        if s_field(&v, &["item_id"]) == item
                            && s_field(&v, &["kind"]) == kind
                            && v.get("candidates").and_then(Value::as_array).is_some() =>
                    {
                        results.set(v)
                    }
                    Ok(_) => picker
                        .error
                        .set("Artwork choices did not match this title. Try reloading.".into()),
                    Err(e) => picker.error.set(e.to_string()),
                }
            }),
        );
    }));
    let alternatives = k::dyn_v(Box::new(move || {
        let kind = kind.get();
        let data = results.get();
        let mut cards = Vec::new();
        let current = if kind == "poster" {
            poster.clone()
        } else {
            fanart.clone()
        };
        if !current.is_empty() {
            let failed = dom::sig_bool(false);
            cards.push(
                view! {<div class="artwork-option current-art"><div class="artwork-preview">
                    <img src=current alt="Current choice" referrerpolicy="no-referrer"
                        class="sensitive-text"
                        class:art-failed=move ||failed.get() on:error=move |_|failed.set(true)/>
                    {move|| failed.get().then_some("Current preview unavailable")}
                    </div><strong>"Current"</strong>
                </div>}
                .into_any(),
            );
        }
        let mut seen = std::collections::BTreeSet::new();
        let mut invalid = 0;
        let mut count = 0;
        for candidate in arr_field(&data, &["candidates"]) {
            if let Some(choice) = Choice::parse(candidate, &kind) {
                if seen.insert((choice.source.clone(), choice.reference.clone())) {
                    cards.push(picker.card(choice));
                    count += 1;
                }
            } else {
                invalid += 1;
            }
        }
        let automatic=b_field(&data,&["pinned"]).then(||view!{
            <button class="btn sm" type="button" disabled=move||picker.busy.get() on:click=move |_|picker.save(None)>"Use automatic selection"</button>
        });
        view!{
            <div class="flex wrap">{automatic}</div>
            {b_field(&data,&["provider_error"]).then_some("TMDB is unavailable. Try reloading the choices.")}
            {(invalid>0).then_some("Some choices have invalid addresses and cannot be pinned.")}
            {(!data.is_null() && count==0 && invalid==0 && !b_field(&data,&["provider_error"])).then_some("No other images were found for this title.")}
            <div class="artwork-grid" class:wide-preview=kind=="fanart">{cards}</div>
        }.into_any()
    }));
    view!{
        <div class="stack">
            <div class="flex wrap artwork-controls">
                <button type="button" class="btn sm" disabled=move|| picker.busy.get() aria-pressed=move||(kind.get()=="poster").to_string()
                    on:click=move |_|kind.set("poster".into())>"Posters"</button>
                <button type="button" class="btn sm" disabled=move|| picker.busy.get() aria-pressed=move||(kind.get()=="fanart").to_string()
                    on:click=move |_|kind.set("fanart".into())>"Backgrounds"</button>
                <button type="button" class="btn sm" disabled=move|| picker.busy.get()||loading.get()
                    on:click=move |_|picker.reload.update(|n|*n+=1)>"Reload choices"</button>
                <span role="status">{move||if loading.get(){"Loading choices…"}else if picker.busy.get(){"Saving…"}else{""}}</span>
            </div>
            <div class="fg-danger brk-word" role="alert">{move ||picker.error.get()}</div>
            {alternatives}
        </div>
    }.into_any()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pin_reference_is_distinct_from_preview_and_must_be_valid() {
        let r = json!({"source":"sidecar","source_ref":"/library/one/poster.jpg","kind":"poster","preview_url":"/api/v1/artwork/Test?exp=7&sig=abcd"});
        let payload = Choice::parse(&r, "poster").unwrap().payload();
        assert_eq!(
            s_field(&payload, &["source_ref"]),
            "/library/one/poster.jpg"
        );
        assert!(payload.get("preview_url").is_none());
        assert!(Choice::parse(&r, "fanart").is_none());
        assert!(Choice::parse(&json!({"kind":"poster","source":"plex","source_ref":"","preview_url":"/api/v1/artwork/Test?exp=7&sig=a"}),"poster").is_none());
        assert!(!valid_remote("https://image.tmdb.org.example.com/bad"));
        assert!(valid_remote("https://image.tmdb.org/t/p/original/file.jpg"));
    }
}
