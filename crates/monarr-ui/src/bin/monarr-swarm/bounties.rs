//! Sharing rewards section (2-phase dry-run + confirm fill submission).

use crate::{
    add, badge, btn_click, el, el_text, get_arr, get_bool, get_str, metric, obj_set,
    request_two_phase, SwarmState,
};
use std::cell::RefCell;
use std::rc::Rc;
use wasm_bindgen::JsValue;

pub(crate) fn render_section(
    st: &Rc<RefCell<SwarmState>>,
    parent: &web_sys::Element,
    data: &JsValue,
    requests: Option<&JsValue>,
) -> Result<(), JsValue> {
    let doc = st.borrow().doc.clone();
    let card = el(&doc, "div", "card stack")?;
    add(
        &card,
        &el_text(&doc, "h3", "card-title", "Sharing rewards")?,
    )?;
    let requests = requests
        .map(|data| get_arr(data, "requests"))
        .unwrap_or_else(js_sys::Array::new);
    let open: std::collections::BTreeMap<_, _> = requests
        .iter()
        .filter(|r| matches!(get_str(r, "status").as_str(), "open" | "reopened"))
        .map(|r| (get_str(&r, "request_id"), get_str(&r, "title")))
        .filter(|(id, _)| !id.is_empty())
        .collect();
    let list = get_arr(data, "bounties");
    if list.length() == 0 {
        add(
            &card,
            &el_text(
                &doc,
                "p",
                "field-hint",
                "No releases with sharing rewards to show.",
            )?,
        )?;
        add(parent, &card)?;
        return Ok(());
    }
    add(&card, &el_text(&doc, "p", "field-hint", "The multiplier shows how much sharing earns. Submit only your own published release after checking that it matches the linked request.")?)?;
    let wrap = el(&doc, "div", "swarm-table-wrap")?;
    let table = el(&doc, "table", "swarm-table")?;
    let thead = el(&doc, "thead", "")?;
    let hr = el(&doc, "tr", "")?;
    for h in [
        "Release",
        "Multiplier",
        "Networks sharing",
        "Conditions",
        "Action",
    ] {
        add(&hr, &el_text(&doc, "th", "", h)?)?;
    }
    add(&thead, &hr)?;
    add(&table, &thead)?;
    let tb = el(&doc, "tbody", "")?;
    for item in list.iter() {
        let tr = el(&doc, "tr", "")?;
        let ih = get_str(&item, "info_hash_v1");
        add(
            &tr,
            &el_text(
                &doc,
                "td",
                "sensitive-text brk-all",
                &get_str(&item, "title"),
            )?,
        )?;
        add(
            &tr,
            &el_text(
                &doc,
                "td",
                "mono",
                &metric(&item, "bounty_multiplier", |n| format!("{n}×")),
            )?,
        )?;
        add(
            &tr,
            &el_text(
                &doc,
                "td",
                "mono",
                &metric(&item, "effective_seeders_subnets", |n| n.to_string()),
            )?,
        )?;
        let f_td = el(&doc, "td", "")?;
        let mut any_flag = false;
        if get_bool(&item, "is_freeleech") {
            add(&f_td, &badge(&doc, "is-ok", "●", "Free download")?)?;
            any_flag = true;
        }
        let q_state = get_str(&item, "quarantined_state");
        if !q_state.is_empty() && q_state != "active" && q_state != "none" {
            add(
                &f_td,
                &badge(&doc, "is-danger", "✕", "Release unavailable")?,
            )?;
            any_flag = true;
        }
        if !any_flag {
            add(&f_td, &el_text(&doc, "span", "field-hint", "—")?)?;
        }
        add(&tr, &f_td)?;
        let a_td = el(&doc, "td", "")?;
        let st_fill = Rc::clone(st);
        let req_id = get_str(&item, "fulfills_request_id");
        if let Some(title) = open.get(&req_id).filter(|t| !t.is_empty()) {
            add(
                &a_td,
                &el_text(
                    &doc,
                    "p",
                    "field-hint sensitive-text brk-all",
                    &format!("Request · {title}"),
                )?,
            )?;
        }
        if get_bool(&item, "local_release")
            && open.contains_key(&req_id)
            && q_state == "active"
            && !ih.is_empty()
        {
            add(
                &a_td,
                &btn_click(&doc, "btn sm", "Review submission", move || {
                    let p = js_sys::Object::new();
                    obj_set(&p, "info_hash_v1", JsValue::from_str(&ih));
                    obj_set(&p, "request_id", JsValue::from_str(&req_id));
                    request_two_phase(Rc::clone(&st_fill), "/api/v1/swarm/bounties/fill", p);
                })?,
            )?;
        } else {
            let reason = if req_id.is_empty() {
                "No linked request"
            } else if !open.contains_key(&req_id) {
                "Request unavailable"
            } else if q_state != "active" || ih.is_empty() {
                "Release unavailable"
            } else {
                "Submission unavailable"
            };
            add(&a_td, &el_text(&doc, "span", "field-hint", reason)?)?;
        }
        add(&tr, &a_td)?;
        add(&tb, &tr)?;
    }
    add(&table, &tb)?;
    add(&wrap, &table)?;
    add(&card, &wrap)?;
    add(parent, &card)?;
    Ok(())
}
