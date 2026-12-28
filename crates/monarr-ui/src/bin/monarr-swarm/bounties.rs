//! Sharing rewards section (2-phase dry-run + confirm fill submission).

use crate::{
    add, badge, btn_click, el, el_text, get_arr, get_bool, get_num, get_str, obj_set,
    request_two_phase, SwarmState,
};
use std::cell::RefCell;
use std::rc::Rc;
use wasm_bindgen::JsValue;

pub(crate) fn render_section(
    st: &Rc<RefCell<SwarmState>>,
    parent: &web_sys::Element,
    data: &JsValue,
    requests: &JsValue,
) -> Result<(), JsValue> {
    let doc = st.borrow().doc.clone();
    let card = el(&doc, "div", "card stack")?;
    add(
        &card,
        &el_text(&doc, "h3", "card-title", "Active Bounties")?,
    )?;
    let open: std::collections::BTreeSet<_> = get_arr(requests, "requests")
        .iter()
        .filter(|r| get_str(r, "status").eq_ignore_ascii_case("open"))
        .map(|r| get_str(&r, "request_id"))
        .filter(|id| !id.is_empty())
        .collect();
    let list = get_arr(data, "bounties");
    if list.length() == 0 {
        add(
            &card,
            &el_text(&doc, "p", "field-hint", "No active bounties right now.")?,
        )?;
        add(&parent, &card)?;
        return Ok(());
    }
    add(&card, &el_text(&doc,"p","field-hint","The multiplier shows the sharing reward. You can submit your own published release when it matches an open request.")?)?;
    let wrap = el(&doc, "div", "swarm-table-wrap")?;
    let table = el(&doc, "table", "swarm-table")?;
    let thead = el(&doc, "thead", "")?;
    let hr = el(&doc, "tr", "")?;
    for h in [
        "Release",
        "Multiplier",
        "Sharing networks",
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
            &el_text(&doc, "td", "sensitive-text", &get_str(&item, "title"))?,
        )?;
        add(
            &tr,
            &el_text(
                &doc,
                "td",
                "mono",
                &format!("{:.1}x", get_num(&item, "bounty_multiplier")),
            )?,
        )?;
        add(
            &tr,
            &el_text(
                &doc,
                "td",
                "mono",
                &format!("{}", get_num(&item, "effective_seeders_subnets") as i64),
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
            add(&f_td, &badge(&doc, "is-danger", "✕", &q_state)?)?;
            any_flag = true;
        }
        if !any_flag {
            add(&f_td, &el_text(&doc, "span", "field-hint", "—")?)?;
        }
        add(&tr, &f_td)?;
        let a_td = el(&doc, "td", "")?;
        let st_fill = Rc::clone(st);
        let req_id = get_str(&item, "fulfills_request_id");
        if get_bool(&item, "local_release") && open.contains(&req_id) && q_state == "active" {
            add(
                &a_td,
                &btn_click(&doc, "btn sm", "Review submission", move || {
                    let p = js_sys::Object::new();
                    obj_set(&p, "info_hash_v1", JsValue::from_str(&ih));
                    if !req_id.is_empty() {
                        obj_set(&p, "request_id", JsValue::from_str(&req_id));
                    }
                    request_two_phase(Rc::clone(&st_fill), "/api/v1/swarm/bounties/fill", p);
                })?,
            )?;
        } else {
            let reason = if req_id.is_empty() {
                "No linked request"
            } else if !open.contains(&req_id) {
                "Request unavailable"
            } else if q_state != "active" {
                "Release unavailable"
            } else {
                "Uploader only"
            };
            add(&a_td, &el_text(&doc, "span", "field-hint", reason)?)?;
        }
        add(&tr, &a_td)?;
        add(&tb, &tr)?;
    }
    add(&table, &tb)?;
    add(&wrap, &table)?;
    add(&card, &wrap)?;
    add(&parent, &card)?;
    Ok(())
}
