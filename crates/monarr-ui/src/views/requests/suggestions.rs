use crate::api::{api_get, api_put, arr_field, i_field, s_field};
use crate::components::dom as d;
use crate::json_lite::{json, Value};
use crate::state::{AppState, AuthSession};
use leptos::prelude::*;
use std::sync::Arc;
use wasm_bindgen_futures::spawn_local;

const SUGGESTIONS_ENDPOINT: &str = "/api/v1/requests/suggestions";
const MAX_SUGGESTIONS: usize = 12;
const CONSENT_NOTICE: &str = "suggestion-consent";
const CONSENT_UNCONFIRMED: &str =
    "Monarr couldn’t confirm the change. Refresh and check your suggestion settings.";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SuggestionItem {
    pub kind: String,
    pub provider_id: i64,
    pub tmdb_id: Option<i64>,
    pub title: String,
    pub year: Option<i64>,
    pub reason: String,
}

impl SuggestionItem {
    pub fn to_discover_value(&self) -> Option<Value> {
        let tid = self.tmdb_id.filter(|&id| id > 0)?;
        let mut val = json!({
            "title": self.title.as_str(),
            "kind": self.kind.as_str(),
            "media_type": self.kind.as_str(),
            "tmdb_id": tid,
        });
        if let Some(y) = self.year.filter(|&yr| yr > 0) {
            if let Some(obj) = val.as_object_mut() {
                obj.insert("year".into(), json!(y));
            }
        }
        Some(val)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SuggestionsPayload {
    pub enabled: bool,
    pub results: Vec<SuggestionItem>,
}

pub fn can_use_suggestions_session(auth: &AuthSession) -> bool {
    auth.checked && auth.unlocked && auth.auth_required && auth.session_user
}

pub fn is_hide_status(status: u16) -> bool {
    matches!(status, 401 | 403 | 404 | 501 | 503)
}

pub fn build_consent_action(enabled: bool) -> Value {
    json!({
        "op": "consent",
        "enabled": enabled,
    })
}

pub fn build_watched_action(request_id: &str) -> Option<Value> {
    let trimmed = request_id.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(json!({
        "op": "watched",
        "request_id": trimmed,
    }))
}

pub fn build_dismiss_action(kind: &str, provider_id: i64) -> Option<Value> {
    let k = kind.trim().to_ascii_lowercase();
    if (k != "movie" && k != "tv") || provider_id <= 0 {
        return None;
    }
    Some(json!({
        "op": "dismiss",
        "kind": k,
        "provider_id": provider_id,
    }))
}

pub fn parse_suggestion_item(v: &Value) -> Option<SuggestionItem> {
    let kind = s_field(v, &["kind"]).trim().to_ascii_lowercase();
    if kind != "movie" && kind != "tv" {
        return None;
    }
    let provider_id = i_field(v, &["provider_id"]);
    if provider_id <= 0 {
        return None;
    }
    let title = s_field(v, &["title"]).trim().to_string();
    if title.is_empty() {
        return None;
    }
    let year = v.get("year").and_then(Value::as_i64).filter(|&y| y > 0);
    let reason = s_field(v, &["reason"]).trim().to_string();
    let tmdb_id = if kind == "movie" {
        Some(provider_id)
    } else {
        let explicit = i_field(v, &["tmdb_id", "tmdbId"]);
        (explicit > 0).then_some(explicit)
    };
    Some(SuggestionItem {
        kind,
        provider_id,
        tmdb_id,
        title,
        year,
        reason,
    })
}

pub fn parse_suggestions_response(v: &Value) -> Option<SuggestionsPayload> {
    let obj = v.as_object()?;
    let enabled = obj.get("enabled").and_then(Value::as_bool)?;
    let results = if enabled {
        arr_field(v, &["results"])
            .iter()
            .filter_map(parse_suggestion_item)
            .take(MAX_SUGGESTIONS)
            .collect()
    } else {
        Vec::new()
    };
    Some(SuggestionsPayload { enabled, results })
}

fn confirms_consent(v: &Value, parsed: &SuggestionsPayload, expected: bool) -> bool {
    parsed.enabled == expected
        && v.get("results")
            .and_then(Value::as_array)
            .is_some_and(|items| expected || items.is_empty())
}

pub fn should_show_watched_action(
    supported: bool,
    enabled: bool,
    horizon_off: bool,
    status_lc: &str,
    request_id: &str,
) -> bool {
    supported
        && enabled
        && !horizon_off
        && status_lc == "available"
        && !request_id.trim().is_empty()
}

#[derive(Clone, Copy)]
pub struct SuggestionsState {
    pub supported: RwSignal<bool>,
    pub enabled: RwSignal<bool>,
    pub horizon_off: RwSignal<bool>,
    pub results: RwSignal<Vec<SuggestionItem>>,
    pub busy: RwSignal<bool>,
    pub epoch: RwSignal<u64>,
    pub get_seq: RwSignal<u64>,
    pub hidden_for_session: RwSignal<bool>,
    unconfirmed_consent: RwSignal<Option<bool>>,
}

enum PutOp {
    Consent(bool),
    Dismiss(String, i64),
    Watched,
}

impl SuggestionsState {
    pub fn new() -> Self {
        Self {
            supported: d::sig_bool(false),
            enabled: d::sig_bool(false),
            horizon_off: d::sig_bool(false),
            results: RwSignal::new(Vec::new()),
            busy: d::sig_bool(false),
            epoch: RwSignal::new(0),
            get_seq: RwSignal::new(0),
            hidden_for_session: d::sig_bool(false),
            unconfirmed_consent: RwSignal::new(None),
        }
    }

    pub fn clear_all(&self) {
        let _ = self.supported.try_set(false);
        let _ = self.enabled.try_set(false);
        let _ = self.horizon_off.try_set(false);
        let _ = self.results.try_set(Vec::new());
        let _ = self.busy.try_set(false);
    }

    pub fn reset_for_auth_change(&self) {
        let _ = self.epoch.try_update(|e| *e = e.wrapping_add(1));
        let _ = self.get_seq.try_update(|s| *s = s.wrapping_add(1));
        let _ = self.hidden_for_session.try_set(false);
        let _ = self.unconfirmed_consent.try_set(None);
        self.clear_all();
    }

    fn is_live_epoch(&self, app: AppState, req_epoch: u64) -> bool {
        let auth = app.auth.get_untracked();
        self.epoch.try_get_untracked() == Some(req_epoch)
            && can_use_suggestions_session(&auth)
            && auth.requests_available != Some(false)
    }

    fn apply_payload(&self, parsed: SuggestionsPayload) {
        let _ = self.enabled.try_set(parsed.enabled);
        let _ = self.results.try_set(parsed.results);
    }

    fn hide_session(&self) {
        let _ = self.hidden_for_session.try_set(true);
        self.clear_all();
    }

    fn consent_unconfirmed(&self, app: AppState, expected: bool) {
        self.unconfirmed_consent.set(Some(expected));
        app.toast_for(Some(CONSENT_NOTICE), "warn", CONSENT_UNCONFIRMED.into());
    }

    pub fn fetch(&self, app: AppState) {
        if self.busy.get_untracked() {
            return;
        }
        let req_epoch = self.epoch.get_untracked();
        let seq = self.get_seq.get_untracked().wrapping_add(1);
        self.get_seq.set(seq);
        let st = *self;
        spawn_local(async move {
            let res = api_get(SUGGESTIONS_ENDPOINT).await;
            if !st.is_live_epoch(app, req_epoch) || st.get_seq.get_untracked() != seq {
                return;
            }
            match res {
                Ok(v) => {
                    if let Some(parsed) = parse_suggestions_response(&v) {
                        // A fresh read can settle the warning without claiming that
                        // this client performed the change.
                        if st
                            .unconfirmed_consent
                            .get_untracked()
                            .is_some_and(|expected| confirms_consent(&v, &parsed, expected))
                        {
                            st.unconfirmed_consent.set(None);
                            app.toasts.update(|list| {
                                list.retain(|t| t.topic != Some(CONSENT_NOTICE) || t.kind != "warn")
                            });
                        }
                        let _ = st.supported.try_set(true);
                        let _ = st.horizon_off.try_set(false);
                        st.apply_payload(parsed);
                    } else {
                        st.clear_all();
                    }
                }
                Err(e) => {
                    if is_hide_status(e.status) {
                        st.hide_session();
                    }
                }
            }
        });
    }

    #[inline(never)]
    fn submit_put(&self, app: AppState, body: Value, op: PutOp) {
        if app.incognito.get_untracked() || self.busy.get_untracked() {
            return;
        }
        let req_epoch = self.epoch.get_untracked();
        // An older background refresh must not restore choices after a write.
        self.get_seq.update(|seq| *seq = seq.wrapping_add(1));
        self.busy.set(true);
        let st = *self;
        spawn_local(async move {
            let res = api_put(SUGGESTIONS_ENDPOINT, body).await;
            if !st.is_live_epoch(app, req_epoch) {
                return;
            }
            let _ = st.busy.try_set(false);
            match res {
                Ok(v) => {
                    let parsed = parse_suggestions_response(&v);
                    match op {
                        PutOp::Consent(next_enabled) => {
                            let Some(p) = parsed.filter(|p| confirms_consent(&v, p, next_enabled))
                            else {
                                st.consent_unconfirmed(app, next_enabled);
                                return;
                            };
                            st.unconfirmed_consent.set(None);
                            let _ = st.supported.try_set(true);
                            st.apply_payload(p);
                            let message = if next_enabled {
                                "Suggestions enabled"
                            } else {
                                if st.horizon_off.get_untracked() {
                                    st.clear_all();
                                }
                                "Suggestions off. Watched and dismissed choices cleared. Your requests are unchanged."
                            };
                            app.toast_for(Some(CONSENT_NOTICE), "ok", message.into());
                        }
                        PutOp::Dismiss(kind, provider_id) => {
                            if let Some(p) = parsed {
                                st.apply_payload(p);
                            } else {
                                let _ = st.results.try_update(|list| {
                                    list.retain(|it| {
                                        !(it.kind == kind && it.provider_id == provider_id)
                                    });
                                });
                            }
                        }
                        PutOp::Watched => {
                            if let Some(p) = parsed {
                                st.apply_payload(p);
                            } else {
                                st.fetch(app);
                            }
                            app.toast("ok", "Marked watched for suggestions");
                        }
                    }
                }
                Err(e) => {
                    if let PutOp::Consent(next_enabled) = op {
                        st.consent_unconfirmed(app, next_enabled);
                    } else if matches!(op, PutOp::Watched) && matches!(e.status, 403 | 404) {
                        app.toast("warn", "Only your own available requests can be marked as watched. Refresh to check this request.");
                    } else if is_hide_status(e.status) {
                        st.hide_session();
                    } else {
                        app.toast("danger", e.to_string());
                    }
                }
            }
        });
    }

    pub fn set_consent(&self, app: AppState, next_enabled: bool) {
        self.submit_put(
            app,
            build_consent_action(next_enabled),
            PutOp::Consent(next_enabled),
        );
    }

    pub fn dismiss(&self, app: AppState, kind: String, provider_id: i64) {
        if let Some(body) = build_dismiss_action(&kind, provider_id) {
            self.submit_put(app, body, PutOp::Dismiss(kind, provider_id));
        }
    }

    pub fn mark_watched(&self, app: AppState, request_id: String) {
        if let Some(body) = build_watched_action(&request_id) {
            self.submit_put(app, body, PutOp::Watched);
        }
    }
}

pub fn bind_suggestions_effects(app: AppState, sug: SuggestionsState) {
    let last_auth_key = d::sig_opt_str();

    Effect::new(move |_| {
        let auth = app.auth.get();
        let _tick = app.refresh_tick.get();
        let mods_loaded = !app.modules.get().is_empty();
        let req_active = auth.requests_available != Some(false)
            && (!mods_loaded || app.module_active("requests"));
        let horizon_active =
            auth.suggestions_available && (!mods_loaded || app.module_active("horizon"));

        let flags = (auth.checked as u8)
            | ((auth.unlocked as u8) << 1)
            | ((auth.auth_required as u8) << 2)
            | ((auth.session_user as u8) << 3)
            | ((req_active as u8) << 4);
        let auth_key = crate::api::sbuf!(
            flags,
            "\0",
            auth.role,
            "\0",
            auth.username,
            "\0",
            auth.user_id
        );
        if last_auth_key.get_untracked().as_deref() != Some(auth_key.as_str()) {
            last_auth_key.set(Some(auth_key));
            sug.reset_for_auth_change();
        }

        if !can_use_suggestions_session(&auth) || !req_active {
            sug.clear_all();
            return;
        }

        if !horizon_active {
            // A user can still withdraw consent when recommendations are offline.
            sug.get_seq.update(|id| *id = id.wrapping_add(1));
            sug.horizon_off.set(true);
            sug.supported.set(true);
            sug.results.set(Vec::new());
            return;
        }

        let _ = sug.horizon_off.try_set(false);
        if sug.hidden_for_session.get_untracked() {
            return;
        }

        sug.fetch(app);
    });
}

#[inline(never)]
fn render_suggestion_row(
    app: AppState,
    sug: SuggestionsState,
    item: SuggestionItem,
    busy: bool,
    on_open: &Arc<dyn Fn(Value) + Send + Sync>,
) -> AnyView {
    let heading = match item.year {
        Some(y) => crate::api::sbuf!(item.title, " (", y, ")"),
        None => item.title.clone(),
    };
    let kind_lbl = if item.kind == "tv" { "TV" } else { "Movie" };
    let incog = app.incognito.get();
    let mut left = vec![d::el(
        "flex wrap",
        vec![
            d::strong_cls("sensitive-text", heading),
            d::span_t("badge", kind_lbl.to_string()),
        ],
    )];
    if !item.reason.is_empty() {
        left.push(d::div_t("field-hint sensitive-text", item.reason.clone()));
    }

    let mut acts = Vec::new();
    if let Some(discover_val) = item.to_discover_value() {
        let cb = Arc::clone(on_open);
        acts.push(d::btn_aria_boxed(
            "btn xs primary",
            "Open".to_string(),
            if incog {
                "Open suggestion to request".to_string()
            } else {
                crate::api::fmt_wrap("Open ", &(item.title), " to request")
            },
            String::new(),
            busy,
            Box::new(move || {
                if !app.incognito.get_untracked() {
                    cb(discover_val.clone());
                }
            }),
        ));
    }

    let d_kind = item.kind;
    let d_id = item.provider_id;
    acts.push(d::btn_aria_boxed(
        "btn xs",
        "Dismiss".to_string(),
        if incog {
            "Dismiss suggestion".to_string()
        } else {
            crate::api::fmt_pre("Dismiss ", &(item.title))
        },
        String::new(),
        busy,
        Box::new(move || sug.dismiss(app, d_kind.clone(), d_id)),
    ));

    d::el(
        "subbox row",
        vec![d::el("mw-0", left), d::el("flex wrap", acts)],
    )
}

fn consent_button(app: AppState, sug: SuggestionsState, enable: bool) -> AnyView {
    d::dyn_v_boxed(Box::new(move || {
        let busy = sug.busy.get();
        let (class, label, aria) = if enable {
            (
                "btn sm primary",
                "Enable Suggestions",
                "Enable local suggestions",
            )
        } else {
            (
                "btn sm danger",
                "Disable & Clear Data",
                "Disable local suggestions and clear data",
            )
        };
        d::btn_aria_boxed(
            class,
            if busy { "Updating…" } else { label }.into(),
            aria.into(),
            String::new(),
            busy,
            Box::new(move || sug.set_consent(app, enable)),
        )
    }))
}

fn suggestion_privacy(app: AppState, sug: SuggestionsState, offline: bool) -> AnyView {
    let (label, explanation) = if offline {
        (
            "Personal suggestions & privacy",
            "Suggestions are unavailable. If you used them, you can still turn them off and clear your saved choices. Your requests stay in place.",
        )
    } else {
        (
            "Turn off suggestions",
            "Turning off suggestions clears the list of titles you marked as watched or dismissed for suggestions. Your requests stay in place.",
        )
    };
    d::details_box(
        "work-disclosure",
        "",
        d::text(label),
        vec![d::el(
            "stack g-8",
            vec![
                d::div_s("field-hint", explanation),
                d::el("flex wrap", vec![consent_button(app, sug, false)]),
            ],
        )],
    )
}

pub fn render_suggestions_panel(
    app: AppState,
    sug: SuggestionsState,
    on_open: Arc<dyn Fn(Value) + Send + Sync>,
) -> AnyView {
    // Background refreshes should leave a review open until the state changes.
    let offline = Memo::new(move |_| sug.horizon_off.get());
    let enabled = Memo::new(move |_| sug.enabled.get());
    d::show_if_boxed(
        Box::new(move || {
            let auth = app.auth.get();
            can_use_suggestions_session(&auth) && sug.supported.get()
        }),
        Box::new(move || {
            let _ = sug.epoch.get();
            if offline.get() {
                return suggestion_privacy(app, sug, true);
            }
            let on = enabled.get();
            let on_open_outer = Arc::clone(&on_open);
            d::section(
                "card",
                vec![
                    d::el(
                        "flex wrap",
                        vec![
                            d::div_s("card-title", "Personal Suggestions"),
                            if on {
                                d::span_t("badge ok", "Opt-in · Local".into())
                            } else {
                                d::span_t("badge info", "Off".into())
                            },
                        ],
                    ),
                    d::div_s(
                        "field-hint",
                        "Monarr suggests similar genres based on requests you mark as watched. Your choices stay on this server.",
                    ),
                    if on {
                        suggestion_privacy(app, sug, false)
                    } else {
                        d::el("flex wrap", vec![consent_button(app, sug, true)])
                    },
                    d::dyn_v_boxed(Box::new(move || {
                        if !sug.enabled.get() || sug.horizon_off.get() {
                            return d::empty();
                        }
                        let list = sug.results.get();
                        if list.is_empty() {
                            return d::div_t(
                                "field-hint",
                                "No suggestions yet. Mark an available request as watched to get suggestions.".to_string(),
                            );
                        }
                        let busy = sug.busy.get();
                        let rows: Vec<AnyView> = list
                            .into_iter()
                            .map(|item| {
                                render_suggestion_row(app, sug, item, busy, &on_open_outer)
                            })
                            .collect();
                        d::el("stack", rows)
                    })),
                ],
            )
        }),
    )
}

pub fn render_watched_action(
    app: AppState,
    sug: SuggestionsState,
    id_sv: StoredValue<String>,
    title_sv: StoredValue<String>,
    status_lc: String,
) -> AnyView {
    d::show_if_boxed(
        Box::new(move || {
            let auth = app.auth.get();
            can_use_suggestions_session(&auth)
                && should_show_watched_action(
                    sug.supported.get(),
                    sug.enabled.get(),
                    sug.horizon_off.get(),
                    &status_lc,
                    &id_sv.get_value(),
                )
        }),
        Box::new(move || {
            d::dyn_v_boxed(Box::new(move || {
                let aria = if app.incognito.get() {
                    "Mark item as watched for suggestions".to_string()
                } else {
                    crate::api::fmt_wrap(
                        "Mark ",
                        &(title_sv.get_value()),
                        " as watched for suggestions",
                    )
                };
                d::btn_aria_boxed(
                    "btn xs",
                    "Watched".to_string(),
                    aria,
                    String::new(),
                    sug.busy.get(),
                    Box::new(move || sug.mark_watched(app, id_sv.get_value())),
                )
            }))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::{
        build_consent_action, build_dismiss_action, build_watched_action,
        can_use_suggestions_session, is_hide_status, parse_suggestions_response,
        should_show_watched_action, SuggestionItem,
    };
    use crate::json_lite::json;
    use crate::state::AuthSession;

    #[test]
    fn session_gating_requires_checked_unlocked_auth_required() {
        let mut auth = AuthSession::default();
        assert!(!can_use_suggestions_session(&auth));
        auth.checked = true;
        auth.unlocked = true;
        assert!(!can_use_suggestions_session(&auth));
        auth.auth_required = true;
        assert!(!can_use_suggestions_session(&auth));
        auth.session_user = true;
        assert!(can_use_suggestions_session(&auth));
    }

    #[test]
    fn hide_statuses_cover_unsupported_token_and_auth_failures() {
        for code in [401, 403, 404, 501, 503] {
            assert!(is_hide_status(code));
        }
        for code in [200, 400, 409, 422, 500] {
            assert!(!is_hide_status(code));
        }
    }

    #[test]
    fn strict_put_payloads_match_contract() {
        assert_eq!(
            build_consent_action(true),
            json!({ "op": "consent", "enabled": true })
        );
        assert_eq!(
            build_consent_action(false),
            json!({ "op": "consent", "enabled": false })
        );
        assert_eq!(
            build_watched_action(" req-42 "),
            Some(json!({ "op": "watched", "request_id": "req-42" }))
        );
        assert_eq!(build_watched_action("   "), None);
        assert_eq!(
            build_dismiss_action("movie", 550),
            Some(json!({ "op": "dismiss", "kind": "movie", "provider_id": 550 }))
        );
        assert_eq!(
            build_dismiss_action("tv", 81189),
            Some(json!({ "op": "dismiss", "kind": "tv", "provider_id": 81189 }))
        );
        assert_eq!(build_dismiss_action("movie", 0), None);
        assert_eq!(build_dismiss_action("anime", 12), None);
    }

    #[test]
    fn parse_response_caps_at_twelve_and_guards_qualified_discover_ids() {
        let mut arr = Vec::new();
        for i in 1..=15 {
            arr.push(json!({
                "kind": if i % 2 == 0 { "tv" } else { "movie" },
                "provider_id": i * 10,
                "title": format!("Title {i}"),
                "year": if i == 1 { json!(2024) } else { json!(null) },
                "reason": "Matches your watched genres"
            }));
        }
        let payload = json!({ "enabled": true, "results": arr });
        let parsed = parse_suggestions_response(&payload).expect("valid payload");
        assert!(parsed.enabled);
        assert_eq!(parsed.results.len(), 12);

        let movie = &parsed.results[0];
        assert_eq!(movie.kind, "movie");
        assert_eq!(movie.year, Some(2024));
        let movie_open = movie.to_discover_value().expect("movie has tmdb id");
        assert_eq!(movie_open.get("tmdb_id").and_then(|v| v.as_i64()), Some(10));

        // TV suggestions carry TVDB provider_id, so without explicit tmdb_id they must not open TMDB detail.
        let tv = &parsed.results[1];
        assert_eq!(tv.kind, "tv");
        assert_eq!(tv.provider_id, 20);
        assert_eq!(tv.to_discover_value(), None);

        let tv_with_tmdb = SuggestionItem {
            kind: "tv".to_string(),
            provider_id: 20,
            tmdb_id: Some(1396),
            title: "Breaking Bad".to_string(),
            year: Some(2008),
            reason: "Matches your watched genres".to_string(),
        };
        assert_eq!(
            tv_with_tmdb
                .to_discover_value()
                .and_then(|v| v.get("tmdb_id").and_then(|x| x.as_i64())),
            Some(1396)
        );
    }

    #[test]
    fn watched_action_only_enabled_for_available_requests_when_opted_in() {
        assert!(should_show_watched_action(
            true,
            true,
            false,
            "available",
            "req-1"
        ));
        assert!(!should_show_watched_action(
            false,
            true,
            false,
            "available",
            "req-1"
        ));
        assert!(!should_show_watched_action(
            true,
            false,
            false,
            "available",
            "req-1"
        ));
        assert!(!should_show_watched_action(
            true,
            true,
            true,
            "available",
            "req-1"
        ));
        assert!(!should_show_watched_action(
            true, true, false, "approved", "req-1"
        ));
        assert!(!should_show_watched_action(
            true,
            true,
            false,
            "available",
            ""
        ));
        assert!(!should_show_watched_action(
            true,
            true,
            false,
            "available",
            "   "
        ));
    }

    #[test]
    fn opt_out_and_item_edge_cases() {
        let disabled = parse_suggestions_response(&json!({
            "enabled": false,
            "results": [{
                "kind": "movie",
                "provider_id": 550,
                "title": "Fight Club",
                "year": 1999,
                "reason": "Drama"
            }]
        }))
        .expect("valid disabled payload");
        assert!(!disabled.enabled);
        assert!(disabled.results.is_empty());

        assert_eq!(
            build_dismiss_action("  TV ", 81189),
            Some(json!({ "op": "dismiss", "kind": "tv", "provider_id": 81189 }))
        );

        let no_year = SuggestionItem {
            kind: "movie".to_string(),
            provider_id: 550,
            tmdb_id: Some(550),
            title: "Fight Club".to_string(),
            year: Some(0),
            reason: String::new(),
        };
        let discover = no_year.to_discover_value().expect("movie has tmdb id");
        assert!(discover.get("year").is_none());
    }
}
