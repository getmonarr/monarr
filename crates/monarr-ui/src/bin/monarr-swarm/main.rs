//! On-demand Monarr Mycelium (private swarm) WASM module.
//!
//! Pure `wasm-bindgen` + `web-sys` + `js-sys` (no `leptos`) so the combined
//! gzipped bundle stays well below the 128 KiB lazy-module budget.

#[cfg(target_arch = "wasm32")]
mod bindings;
#[cfg(target_arch = "wasm32")]
mod bounties;
#[cfg(target_arch = "wasm32")]
mod confirm;
#[cfg(target_arch = "wasm32")]
mod ingest;
#[cfg(target_arch = "wasm32")]
mod repairs;
#[cfg(target_arch = "wasm32")]
mod requests;
#[cfg(target_arch = "wasm32")]
mod standing;
#[cfg(target_arch = "wasm32")]
mod tree;

#[cfg(target_arch = "wasm32")]
use std::cell::RefCell;
#[cfg(target_arch = "wasm32")]
use std::rc::Rc;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::closure::Closure;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::JsCast;
#[cfg(target_arch = "wasm32")]
use wasm_bindgen_futures::{spawn_local, JsFuture};
#[cfg(target_arch = "wasm32")]
use web_sys::{
    Document, Element, Headers, HtmlInputElement, HtmlTextAreaElement, ReferrerPolicy, Request,
    RequestCredentials, RequestInit, RequestMode, Response, Window,
};

fn main() {}

// Keep the posted amount exact through the JSON number round trip.
#[cfg(any(target_arch = "wasm32", test))]
fn pledge_milli_points(input: &str) -> Option<u64> {
    let (whole, fraction) = input.split_once('.').unwrap_or((input, ""));
    if fraction.len() > 3 || !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let milli = whole
        .parse::<u64>()
        .ok()?
        .checked_mul(1000)?
        .checked_add(format!("{fraction:0<3}").parse::<u64>().ok()?)?;
    (1_000_000..=(1_u64 << 53) - 1)
        .contains(&milli)
        .then_some(milli)
}

#[test]
fn request_amounts_are_exact_and_never_rounded_up_to_the_minimum() {
    for value in ["", "999.999", "1e4", "0", "1000.0001", "9007199254741"] {
        assert_eq!(pledge_milli_points(value), None);
    }
    assert_eq!(pledge_milli_points("1000.07"), Some(1_000_070));
    assert_eq!(pledge_milli_points("1001.001"), Some(1_001_001));
}

/// A preview belongs to one intent in a panel. Once submitted, the outcome
/// belongs to the mounted console and survives panel navigation.
#[cfg(any(target_arch = "wasm32", test))]
#[derive(Default)]
struct ActionState {
    intent: u64,
    applying: bool,
}

#[cfg(any(target_arch = "wasm32", test))]
impl ActionState {
    fn next_preview(&mut self) -> Option<u64> {
        if self.applying {
            return None;
        }
        self.intent = self.intent.wrapping_add(1);
        Some(self.intent)
    }

    fn current(&self, intent: u64) -> bool {
        self.intent == intent && !self.applying
    }

    fn submit(&mut self, intent: u64) -> bool {
        if !self.current(intent) {
            return false;
        }
        self.applying = true;
        true
    }

    fn finish(&mut self) {
        self.applying = false;
        self.intent = self.intent.wrapping_add(1);
    }

    fn panel_changed(&mut self) {
        if !self.applying {
            self.finish();
        }
    }
}

#[cfg(target_arch = "wasm32")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Panel {
    Standing,
    Tree,
    Bounties,
    Ingest,
}

#[cfg(target_arch = "wasm32")]
impl Panel {
    pub(crate) fn from_hash(hash: &str) -> Self {
        match hash.trim_start_matches('#').to_ascii_lowercase().as_str() {
            "tree" => Self::Tree,
            "bounties" | "requests" => Self::Bounties,
            "ingest" | "policy" => Self::Ingest,
            _ => Self::Standing,
        }
    }

    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Standing => "standing",
            Self::Tree => "tree",
            Self::Bounties => "bounties",
            Self::Ingest => "ingest",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Standing => "Status & repairs",
            Self::Tree => "Members & invites",
            Self::Bounties => "Requests & rewards",
            Self::Ingest => "Sharing rules",
        }
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) struct PendingConfirm {
    pub endpoint: String,
    pub action: &'static str,
    pub confirm_token: String,
    pub expires_in_secs: i64,
    expires_ms: f64,
    _expiry: Option<bindings::Expiry>,
    pub payload_obj: js_sys::Object,
    pub preview_text: String,
    pub can_apply: bool,
}

#[cfg(target_arch = "wasm32")]
pub(crate) struct SwarmState {
    pub doc: Document,
    pub win: Window,
    pub root: Element,
    pub body: Element,
    pub status_el: Element,
    pub confirm_el: Element,
    pub tab_btns: Vec<(Panel, Element)>,
    pub active: Panel,
    pub epoch: u64,
    action: ActionState,
    pub confirm: Option<PendingConfirm>,
    previewing: bool,
    pub hash_cb: Option<Closure<dyn FnMut()>>,
}

#[cfg(target_arch = "wasm32")]
thread_local! {
    static STATE: RefCell<Option<Rc<RefCell<SwarmState>>>> = const { RefCell::new(None) };
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
pub fn mount_swarm(root_selector: &str) -> Result<(), JsValue> {
    unmount_swarm();
    let win = web_sys::window().ok_or_else(|| JsValue::from_str("missing window"))?;
    let doc = win
        .document()
        .ok_or_else(|| JsValue::from_str("missing document"))?;
    let root = doc
        .query_selector(root_selector)?
        .ok_or_else(|| JsValue::from_str("swarm mount root not found"))?;
    let active = Panel::from_hash(&win.location().hash().unwrap_or_default());

    let shell = el(&doc, "section", "card stack swarm-shell")?;
    shell.set_attribute("aria-label", "Monarr Mycelium")?;

    let head = el(&doc, "div", "swarm-head")?;
    let title_box = el(&doc, "div", "stack")?;
    let h2 = el_text(&doc, "h2", "section-title", "Monarr Mycelium")?;
    let sub = el_text(
        &doc,
        "p",
        "field-hint",
        "Check private transfers, repair files and manage what you share.",
    )?;
    title_box.append_child(&h2)?;
    title_box.append_child(&sub)?;
    head.append_child(&title_box)?;

    let status_el = el(&doc, "div", "field-hint")?;
    status_el.set_attribute("role", "status")?;
    status_el.set_text_content(Some("Ready"));
    let refresh_btn = el_text(&doc, "button", "btn sm", "Refresh")?;
    refresh_btn.set_attribute("type", "button")?;
    let right = el(&doc, "div", "flex wrap ai-c")?;
    right.append_child(&status_el)?;
    right.append_child(&refresh_btn)?;
    head.append_child(&right)?;
    shell.append_child(&head)?;

    let tabs = el(&doc, "nav", "swarm-tabs")?;
    tabs.set_attribute("role", "tablist")?;
    tabs.set_attribute("aria-label", "Mycelium sections")?;
    let mut tab_btns = Vec::new();
    for panel in [Panel::Standing, Panel::Tree, Panel::Bounties, Panel::Ingest] {
        let btn = el_text(&doc, "button", "btn sm swarm-tab", panel.label())?;
        btn.set_attribute("type", "button")?;
        btn.set_attribute("role", "tab")?;
        tabs.append_child(&btn)?;
        tab_btns.push((panel, btn));
    }
    shell.append_child(&tabs)?;

    let confirm_el = el(&doc, "div", "stack")?;
    shell.append_child(&confirm_el)?;

    let body = el(&doc, "div", "stack")?;
    shell.append_child(&body)?;

    root.replace_children_with_node_1(&shell);

    let st = Rc::new(RefCell::new(SwarmState {
        doc,
        win: win.clone(),
        root,
        body,
        status_el,
        confirm_el,
        tab_btns,
        active,
        epoch: 0,
        action: ActionState::default(),
        confirm: None,
        previewing: false,
        hash_cb: None,
    }));

    for (panel, btn) in st.borrow().tab_btns.clone() {
        let st_c = Rc::clone(&st);
        bindings::listen(&btn, "click", move || {
            // A second click on the open section must not wipe its inputs.
            if st_c.borrow().active != panel {
                let _ = st_c.borrow().win.location().set_hash(panel.key());
                switch_panel(&st_c, panel);
            }
        })?;
    }
    {
        let st_c = Rc::clone(&st);
        bindings::listen(&refresh_btn, "click", move || {
            let panel = st_c.borrow().active;
            switch_panel(&st_c, panel);
        })?;
    }
    {
        let st_c = Rc::clone(&st);
        let body = st.borrow().body.clone();
        bindings::listen(&body, "input", move || {
            let mut s = st_c.borrow_mut();
            if s.action.applying || (!s.previewing && s.confirm.is_none()) {
                return;
            }
            s.action.finish();
            s.previewing = false;
            s.confirm = None;
            drop(s);
            set_status(&st_c, "Details changed");
            show_confirm_msg(
                &st_c,
                "banner info",
                "Details changed. Review the updated values before confirming.",
            );
        })?;
    }
    {
        let st_c = Rc::clone(&st);
        let cb = Closure::<dyn FnMut()>::new(move || {
            let h = st_c.borrow().win.location().hash().unwrap_or_default();
            let p = Panel::from_hash(&h);
            if st_c.borrow().active != p {
                switch_panel(&st_c, p);
            }
        });
        let _ = win.add_event_listener_with_callback("hashchange", cb.as_ref().unchecked_ref());
        st.borrow_mut().hash_cb = Some(cb);
    }

    STATE.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&st)));
    switch_panel(&st, active);
    Ok(())
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
pub fn unmount_swarm() {
    bindings::unmount();
    STATE.with(|slot| {
        if let Some(st) = slot.borrow_mut().take() {
            let mut s = st.borrow_mut();
            s.epoch = s.epoch.wrapping_add(1);
            s.action.finish();
            if let Some(cb) = s.hash_cb.take() {
                let _ = s
                    .win
                    .remove_event_listener_with_callback("hashchange", cb.as_ref().unchecked_ref());
            }
            s.confirm = None;
            s.root.set_text_content(Some(""));
        }
    });
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn switch_panel(st: &Rc<RefCell<SwarmState>>, panel: Panel) {
    let epoch = {
        let mut s = st.borrow_mut();
        s.active = panel;
        s.epoch = s.epoch.wrapping_add(1);
        s.action.panel_changed();
        s.previewing = false;
        if !s.action.applying {
            s.confirm = None;
            s.confirm_el.set_text_content(Some(""));
        }
        for (p, btn) in &s.tab_btns {
            let on = *p == panel;
            btn.set_class_name(if on {
                "btn sm primary swarm-tab"
            } else {
                "btn sm swarm-tab"
            });
            let _ = btn.set_attribute("aria-selected", if on { "true" } else { "false" });
        }
        s.status_el.set_text_content(Some("Loading…"));
        s.body.set_text_content(Some(""));
        if let Ok(msg) = el_text(&s.doc, "p", "field-hint", "Loading section…") {
            let _ = s.body.append_child(&msg);
        }
        s.epoch
    };
    bindings::release_detached();
    match panel {
        Panel::Standing => standing::load(Rc::clone(st), epoch),
        Panel::Tree => tree::load(Rc::clone(st), epoch),
        Panel::Bounties => {
            let st_c = Rc::clone(st);
            requests::load(st_c, epoch);
        }
        Panel::Ingest => ingest::load(Rc::clone(st), epoch),
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn is_live(st: &Rc<RefCell<SwarmState>>, epoch: u64) -> bool {
    st.borrow().epoch == epoch
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn set_status(st: &Rc<RefCell<SwarmState>>, text: &str) {
    st.borrow().status_el.set_text_content(Some(text));
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn set_error(st: &Rc<RefCell<SwarmState>>, msg: &str) {
    let doc = st.borrow().doc.clone();
    let body = st.borrow().body.clone();
    set_status(st, "Error");
    body.set_text_content(Some(""));
    if let Ok(box_el) = el(&doc, "div", "banner danger") {
        let _ = box_el.set_attribute("role", "alert");
        if let Ok(span) = el_text(&doc, "span", "f-1 sensitive-text", msg) {
            let _ = box_el.append_child(&span);
        }
        let st_c = Rc::clone(st);
        if let Ok(retry) = btn_click(&doc, "btn sm", "Retry", move || {
            let panel = st_c.borrow().active;
            switch_panel(&st_c, panel);
        }) {
            let _ = box_el.append_child(&retry);
        }
        bindings::release_detached();
        let _ = body.append_child(&box_el);
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn el(doc: &Document, tag: &str, cls: &str) -> Result<Element, JsValue> {
    let n = doc.create_element(tag)?;
    if !cls.is_empty() {
        n.set_class_name(cls);
    }
    Ok(n)
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn add(parent: &Element, child: &Element) -> Result<(), JsValue> {
    parent.append_child(child).map(|_| ())
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn el_text(doc: &Document, tag: &str, cls: &str, txt: &str) -> Result<Element, JsValue> {
    let n = el(doc, tag, cls)?;
    n.set_text_content(Some(txt));
    Ok(n)
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn badge(
    doc: &Document,
    tone: &str,
    sym: &str,
    label: &str,
) -> Result<Element, JsValue> {
    let b = el(doc, "span", &format!("swarm-badge {tone}"))?;
    let ic = el_text(doc, "span", "", sym)?;
    ic.set_attribute("aria-hidden", "true")?;
    let tx = el_text(doc, "span", "", label)?;
    b.append_child(&ic)?;
    b.append_child(&tx)?;
    Ok(b)
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn disclosure(doc: &Document, label: &str) -> Result<Element, JsValue> {
    let details = el(doc, "details", "swarm-details")?;
    add(&details, &el_text(doc, "summary", "", label)?)?;
    Ok(details)
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn labeled_input(
    doc: &Document,
    label: &str,
    placeholder: &str,
    input_type: &str,
) -> Result<(Element, HtmlInputElement), JsValue> {
    let wrap = el(doc, "label", "swarm-field")?;
    add(&wrap, &el_text(doc, "span", "", label)?)?;
    let inp: HtmlInputElement = doc.create_element("input")?.unchecked_into();
    inp.set_class_name("input-sm");
    inp.set_type(input_type);
    inp.set_placeholder(placeholder);
    wrap.append_child(&inp)?;
    Ok((wrap, inp))
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn labeled_textarea(
    doc: &Document,
    label: &str,
    placeholder: &str,
) -> Result<(Element, HtmlTextAreaElement), JsValue> {
    let wrap = el(doc, "label", "swarm-field")?;
    add(&wrap, &el_text(doc, "span", "", label)?)?;
    let ta: HtmlTextAreaElement = doc.create_element("textarea")?.unchecked_into();
    ta.set_class_name("input-sm");
    ta.set_placeholder(placeholder);
    wrap.append_child(&ta)?;
    Ok((wrap, ta))
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn btn_click(
    doc: &Document,
    cls: &str,
    label: &str,
    on_click: impl FnMut() + 'static,
) -> Result<Element, JsValue> {
    let b = el_text(doc, "button", cls, label)?;
    b.set_attribute("type", "button")?;
    bindings::listen(&b, "click", on_click)?;
    Ok(b)
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn obj_set(obj: &js_sys::Object, k: &str, v: JsValue) {
    let _ = js_sys::Reflect::set(obj, &JsValue::from_str(k), &v);
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn get_val(v: &JsValue, k: &str) -> JsValue {
    js_sys::Reflect::get(v, &JsValue::from_str(k)).unwrap_or(JsValue::UNDEFINED)
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn get_str(v: &JsValue, k: &str) -> String {
    let x = get_val(v, k);
    x.as_string().unwrap_or_default()
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn get_num(v: &JsValue, k: &str) -> f64 {
    get_val(v, k).as_f64().unwrap_or(0.0)
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn metric(v: &JsValue, k: &str, format: impl FnOnce(f64) -> String) -> String {
    get_val(v, k)
        .as_f64()
        .filter(|value| value.is_finite())
        .map(format)
        .unwrap_or_else(|| "Unavailable".into())
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn get_bool(v: &JsValue, k: &str) -> bool {
    get_val(v, k).as_bool().unwrap_or(false)
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn get_arr(v: &JsValue, k: &str) -> js_sys::Array {
    let x = get_val(v, k);
    if js_sys::Array::is_array(&x) {
        x.unchecked_into()
    } else {
        js_sys::Array::new()
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn fmt_ttl(secs: i64) -> String {
    if secs <= 0 {
        return "Expired".to_string();
    }
    let d = secs / 86_400;
    let h = (secs % 86_400) / 3_600;
    let m = (secs % 3_600) / 60;
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else {
        format!("{m}m {}s", secs % 60)
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn fmt_mbp(mbp: f64) -> String {
    let points = format!("{:.3}", mbp / 1000.0);
    format!("{} BP", points.trim_end_matches('0').trim_end_matches('.'))
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn now_hhmm() -> String {
    let d = js_sys::Date::new_0();
    format!("Updated {:02}:{:02}", d.get_hours(), d.get_minutes())
}

#[cfg(target_arch = "wasm32")]
fn read_bearer_token(win: &Window) -> Option<String> {
    // Match `crate::api::get_stored`: check persistent localStorage first, then sessionStorage.
    for storage in [
        win.local_storage().ok().flatten(),
        win.session_storage().ok().flatten(),
    ]
    .into_iter()
    .flatten()
    {
        for key in ["monarr_token", "monarr_bearer"] {
            if let Ok(Some(t)) = storage.get_item(key) {
                let s = t.trim();
                if !s.is_empty() {
                    return Some(s.to_string());
                }
            }
        }
    }
    None
}

#[cfg(target_arch = "wasm32")]
pub(crate) async fn api_json(
    method: &str,
    path: &str,
    body: Option<&js_sys::Object>,
) -> Result<JsValue, String> {
    let win = web_sys::window().ok_or("missing window")?;
    let opts = RequestInit::new();
    opts.set_method(method);
    opts.set_mode(RequestMode::SameOrigin);
    opts.set_credentials(RequestCredentials::SameOrigin);
    opts.set_referrer_policy(ReferrerPolicy::NoReferrer);

    let headers = Headers::new().map_err(|_| "header init failed")?;
    let _ = headers.set("Accept", "application/json");
    if let Some(tok) = read_bearer_token(&win) {
        let _ = headers.set("Authorization", &format!("Bearer {tok}"));
    }
    if let Some(obj) = body {
        let _ = headers.set("Content-Type", "application/json");
        let serialized = js_sys::JSON::stringify(obj)
            .map_err(|_| "json encode failed")?
            .as_string()
            .unwrap_or_else(|| "{}".to_string());
        opts.set_body(&JsValue::from_str(&serialized));
    }
    opts.set_headers(&headers);

    let req = Request::new_with_str_and_init(path, &opts).map_err(|_| "request init failed")?;
    let resp_val = JsFuture::from(win.fetch_with_request(&req))
        .await
        .map_err(|_| "Network request failed".to_string())?;
    let resp: Response = resp_val.unchecked_into();
    let status = resp.status();
    let txt = JsFuture::from(resp.text().map_err(|_| "body read failed")?)
        .await
        .map_err(|_| "body read failed")?
        .as_string()
        .unwrap_or_default();
    if !(200..300).contains(&status) {
        let msg = js_sys::JSON::parse(&txt)
            .ok()
            .map(|v| {
                let e = get_str(&v, "error");
                if e.is_empty() {
                    get_str(&v, "message")
                } else {
                    e
                }
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("HTTP {status}"));
        return Err(msg);
    }
    if txt.trim().is_empty() {
        return Ok(JsValue::NULL);
    }
    js_sys::JSON::parse(&txt).map_err(|_| "Invalid JSON response".to_string())
}

// Some server errors include the submitted voucher, signed order or payload.
// Never repeat those values to the screen or hand them to an aria-live region.
#[cfg(target_arch = "wasm32")]
fn review_failure(error: &str) -> String {
    let reason = error.to_ascii_lowercase();
    let message = if reason.contains("network") {
        "Couldn’t reach Monarr. Check the connection and review again."
    } else if reason.contains("denied")
        || reason.contains("permission")
        || reason.contains("unauthorized")
    {
        "You do not have permission to make this change. Check your account and membership."
    } else if reason.contains("expired") {
        "These details have expired. Refresh this section before trying again."
    } else if reason.contains("balance") || reason.contains("insufficient") {
        "Check your available points and the amount required before trying again."
    } else {
        "Couldn’t prepare the change. Check the details and try again. Nothing was applied."
    };
    message.to_string()
}

/// Executes Phase 1 (dry-run preview) and shows a 2-phase confirmation bar before Phase 2.
#[cfg(target_arch = "wasm32")]
pub(crate) fn request_two_phase(
    st: Rc<RefCell<SwarmState>>,
    endpoint: &'static str,
    payload: js_sys::Object,
) {
    let intent = {
        let mut s = st.borrow_mut();
        let Some(intent) = s.action.next_preview() else {
            return;
        };
        s.confirm = None;
        s.previewing = true;
        s.confirm_el.set_text_content(Some(""));
        bindings::release_detached();
        intent
    };
    obj_set(&payload, "dry_run", JsValue::from_bool(true));
    set_status(&st, "Previewing action…");
    spawn_local(async move {
        let res = api_json("POST", endpoint, Some(&payload)).await;
        if !st.borrow().action.current(intent) {
            return;
        }
        st.borrow_mut().previewing = false;
        match res {
            Ok(v) => {
                let tok = get_str(&v, "confirm_token");
                if tok.is_empty() {
                    set_status(&st, "Review unavailable");
                    show_confirm_msg(
                        &st,
                        "banner warn",
                        "Couldn’t prepare this change. Review it again. Nothing was applied.",
                    );
                    return;
                }
                let expires = get_num(&v, "expires_in_secs") as i64;
                if expires <= 0 {
                    set_status(&st, "Review expired. Review the action again.");
                    return;
                }
                let preview = get_val(&v, "preview");
                if endpoint == "/api/v1/swarm/ingest/backfill" {
                    let plan = get_str(&preview, "plan_id");
                    if plan.is_empty() {
                        set_status(&st, "Review expired. Try again.");
                        return;
                    }
                    if !get_bool(&payload, "stop") && get_num(&preview, "total") == 0.0 {
                        set_status(
                            &st,
                            "No new candidates. Existing Mycelium transfers were skipped.",
                        );
                        return;
                    }
                    obj_set(&payload, "plan_id", JsValue::from_str(&plan));
                }
                let repair = endpoint == repairs::ENDPOINT;
                if repair && get_bool(&preview, "existing") {
                    switch_panel(&st, Panel::Standing);
                    show_confirm_msg(
                        &st,
                        "banner info",
                        "This repair already has a result. Check File repairs below.",
                    );
                    return;
                }
                let can_apply = !repair || get_bool(&preview, "can_rebuild");
                let Some((action, preview_text)) = confirm::summary(endpoint, &payload, &preview)
                else {
                    show_confirm_msg(&st, "banner danger", "The server did not return enough detail to review this change. Nothing was sent for approval.");
                    set_status(&st, "Review unavailable");
                    return;
                };
                let timer = bindings::Expiry::new(&st, intent, expires);
                st.borrow_mut().confirm = Some(PendingConfirm {
                    endpoint: endpoint.to_string(),
                    action,
                    confirm_token: tok,
                    expires_in_secs: expires,
                    expires_ms: js_sys::Date::now() + expires as f64 * 1000.0,
                    _expiry: timer,
                    payload_obj: payload,
                    preview_text,
                    can_apply,
                });
                render_confirm(&st, intent);
                set_status(
                    &st,
                    if can_apply {
                        "Review before confirming"
                    } else {
                        "Check free space"
                    },
                );
            }
            Err(e) => {
                let message = if endpoint.ends_with("/redeem") {
                    "Check the voucher and membership status before trying again.".to_string()
                } else {
                    review_failure(&e)
                };
                show_confirm_msg(&st, "banner danger", &message);
                set_status(&st, "Preview failed");
            }
        }
    });
}

#[cfg(target_arch = "wasm32")]
fn show_confirm_msg(st: &Rc<RefCell<SwarmState>>, cls: &str, msg: &str) {
    let doc = st.borrow().doc.clone();
    let box_el = st.borrow().confirm_el.clone();
    box_el.set_text_content(Some(""));
    bindings::release_detached();
    if let Ok(b) = el_text(&doc, "div", &format!("{cls} sensitive-text"), msg) {
        let _ = b.set_attribute("role", "status");
        let _ = box_el.append_child(&b);
    }
}

#[cfg(target_arch = "wasm32")]
fn expire(st: &Rc<RefCell<SwarmState>>, intent: u64) {
    let mut s = st.borrow_mut();
    if !s.action.current(intent) || s.confirm.take().is_none() {
        return;
    }
    s.action.finish();
    drop(s);
    show_confirm_msg(
        st,
        "banner warn",
        "This review expired. Review the action again to continue.",
    );
    set_status(st, "Review expired");
}

#[cfg(target_arch = "wasm32")]
fn render_confirm(st: &Rc<RefCell<SwarmState>>, intent: u64) {
    let doc = st.borrow().doc.clone();
    let host = st.borrow().confirm_el.clone();
    host.set_text_content(Some(""));
    let (action, ttl, preview_text, repair, can_apply) = {
        let s = st.borrow();
        let Some(c) = &s.confirm else {
            return;
        };
        (
            c.action,
            c.expires_in_secs,
            c.preview_text.clone(),
            c.endpoint == repairs::ENDPOINT,
            c.can_apply,
        )
    };
    let Ok(panel) = el(&doc, "div", "swarm-confirm") else {
        return;
    };
    let _ = panel.set_attribute("role", "region");
    let _ = panel.set_attribute("aria-label", "Confirm action");
    let title = if repair {
        if can_apply {
            "Rebuild files from saved pieces?".into()
        } else {
            "More space may be needed".into()
        }
    } else {
        if ttl >= 60 && ttl % 60 == 0 {
            format!("{action}? · Review expires in {} min", ttl / 60)
        } else {
            format!("{action}? · Review expires in {ttl} seconds")
        }
    };
    if let Ok(h) = el_text(&doc, "strong", "", &title) {
        let _ = panel.append_child(&h);
    }
    if let Ok(pre) = el_text(&doc, "p", "swarm-fenced sensitive-text", &preview_text) {
        let _ = panel.append_child(&pre);
    }
    if let Ok(row) = el(&doc, "div", "flex wrap") {
        let st_ok = Rc::clone(st);
        if can_apply {
            if let Ok(ok_btn) = btn_click(&doc, "btn sm primary", action, move || {
                if st_ok
                    .borrow()
                    .doc
                    .document_element()
                    .and_then(|e| e.get_attribute("data-incognito"))
                    .as_deref()
                    == Some("true")
                {
                    set_status(&st_ok, "Turn off Private mode to review the details first.");
                    return;
                }
                // A background tab may delay the expiry timer.
                if st_ok
                    .borrow()
                    .confirm
                    .as_ref()
                    .is_some_and(|c| js_sys::Date::now() >= c.expires_ms)
                {
                    expire(&st_ok, intent);
                    return;
                }
                let (c, epoch) = {
                    let mut s = st_ok.borrow_mut();
                    if s.confirm.is_none() || !s.action.submit(intent) {
                        return;
                    }
                    (
                        s.confirm.take().expect("checked pending confirmation"),
                        s.epoch,
                    )
                };
                obj_set(&c.payload_obj, "dry_run", JsValue::from_bool(false));
                obj_set(
                    &c.payload_obj,
                    "confirm_token",
                    JsValue::from_str(&c.confirm_token),
                );
                let st_r = Rc::clone(&st_ok);
                show_confirm_msg(&st_r, "banner info", "Applying confirmed action…");
                set_status(&st_r, "Applying…");
                spawn_local(async move {
                    let res = api_json("POST", &c.endpoint, Some(&c.payload_obj)).await;
                    {
                        let mut s = st_r.borrow_mut();
                        if s.action.intent != intent || !s.action.applying {
                            return;
                        }
                        s.action.finish();
                    }
                    match res {
                        Ok(result) => {
                            if is_live(&st_r, epoch) {
                                let p = st_r.borrow().active;
                                switch_panel(&st_r, p);
                            }
                            if c.endpoint == repairs::ENDPOINT {
                                if !is_live(&st_r, epoch) && st_r.borrow().active == Panel::Standing
                                {
                                    switch_panel(&st_r, Panel::Standing);
                                }
                                show_confirm_msg(
                                    &st_r,
                                    "banner info",
                                    "Check File repairs in Status & repairs for the result.",
                                );
                            } else if c.endpoint == "/api/v1/swarm/invites" {
                                let invite = get_val(&result, "invite");
                                if let Some(text) = invite
                                    .is_object()
                                    .then(|| js_sys::JSON::stringify(&invite).ok())
                                    .flatten()
                                    .and_then(|s| s.as_string())
                                {
                                    show_confirm_msg(&st_r, "banner info", "Copy the signed invite now and share it privately. Refreshing clears this view.");
                                    let s = st_r.borrow();
                                    if let Ok(pre) =
                                        el_text(&s.doc, "pre", "swarm-fenced sensitive-text", &text)
                                    {
                                        let _ = s.confirm_el.append_child(&pre);
                                    }
                                } else {
                                    show_confirm_msg(&st_r, "banner danger", "The server did not return an invite. Check your quota before retrying.");
                                }
                            } else {
                                show_confirm_msg(
                                    &st_r,
                                    "banner info",
                                    &format!("{} · Done", c.action),
                                );
                            }
                        }
                        Err(_) => {
                            let e = if c.endpoint.contains("/vouchers/") {
                                "Check pending vouchers.".to_string()
                            } else {
                                String::new()
                            };
                            if c.endpoint == repairs::ENDPOINT
                                && st_r.borrow().active == Panel::Standing
                            {
                                switch_panel(&st_r, Panel::Standing);
                            }
                            show_confirm_msg(&st_r, "banner danger", &format!("Could not confirm the result. Check the current state before retrying. {e}"));
                            set_status(&st_r, "Result unconfirmed");
                        }
                    }
                });
            }) {
                let _ = row.append_child(&ok_btn);
            }
        }
        let st_no = Rc::clone(st);
        if let Ok(cancel_btn) = btn_click(
            &doc,
            "btn sm",
            if can_apply { "Cancel" } else { "Close" },
            move || {
                let mut s = st_no.borrow_mut();
                if !s.action.current(intent) || s.confirm.take().is_none() {
                    return;
                }
                s.action.finish();
                s.confirm_el.set_text_content(Some(""));
                s.status_el.set_text_content(Some("Cancelled"));
                bindings::release_detached();
            },
        ) {
            let _ = row.append_child(&cancel_btn);
        }
        let _ = panel.append_child(&row);
    }
    let _ = host.append_child(&panel);
    let _ = panel.set_attribute("tabindex", "-1");
    if let Some(e) = panel.dyn_ref::<web_sys::HtmlElement>() {
        let _ = e.focus();
    }
}

#[cfg(test)]
mod tests {
    use super::ActionState;

    #[test]
    fn only_latest_preview_can_submit_once() {
        let mut state = ActionState::default();
        let older = state.next_preview().unwrap();
        let latest = state.next_preview().unwrap();
        assert!(!state.current(older));
        assert!(!state.submit(older));
        assert!(state.submit(latest));
        assert!(!state.submit(latest));
        assert!(!state.current(latest));
        assert_eq!(state.next_preview(), None);
        state.finish();
        assert!(!state.submit(latest));
        assert!(state.next_preview().is_some());
    }

    #[test]
    fn panel_change_invalidates_previews_but_keeps_in_flight_apply() {
        let mut state = ActionState::default();
        let abandoned = state.next_preview().unwrap();
        state.panel_changed();
        assert!(!state.current(abandoned));
        let sent = state.next_preview().unwrap();
        assert!(state.submit(sent));
        state.panel_changed();
        assert!(state.applying);
        assert_eq!(state.intent, sent);
        state.finish();
        assert_ne!(state.intent, sent);
    }
}
