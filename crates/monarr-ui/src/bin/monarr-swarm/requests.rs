//! Swarm Requests & Flags sub-panel (combined with Bounties inside the Bounties tab).

use crate::{
    add, api_json, badge, bounties, btn_click, el, el_text, fmt_mbp, get_arr, get_num, get_str,
    is_live, labeled_input, labeled_textarea, now_hhmm, obj_set, request_two_phase, set_error,
    set_status, SwarmState,
};
use std::cell::RefCell;
use std::rc::Rc;
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::spawn_local;

const REPORT_REASONS: &[(&str, &str)] = &[
    ("movie", "Movie"),
    ("tv", "TV series"),
    ("music", "Music"),
    ("book", "Book"),
    ("other", "Other"),
];

pub(super) fn report_reason(code: &str) -> &str {
    REPORT_REASONS
        .iter()
        .find_map(|&(value, label)| (value == code).then_some(label))
        .unwrap_or("Other reported issue")
}

pub(crate) fn load(st: Rc<RefCell<SwarmState>>, epoch: u64) {
    spawn_local(async move {
        let reqs = api_json("GET", "/api/v1/swarm/requests", None).await;
        let bnts = api_json("GET", "/api/v1/swarm/bounties", None).await;
        let flgs = api_json("GET", "/api/v1/swarm/flags", None).await;
        if !is_live(&st, epoch) {
            return;
        }
        match (reqs, bnts, flgs) {
            (Ok(r), Ok(b), Ok(f)) => {
                let _ = render(&st, &r, &b, &f);
                set_status(&st, &now_hhmm());
            }
            (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
                set_error(&st, &format!("Could not load bounties & requests: {e}"));
            }
        }
    });
}

fn render(
    st: &Rc<RefCell<SwarmState>>,
    reqs_data: &JsValue,
    bnts_data: &JsValue,
    flgs_data: &JsValue,
) -> Result<(), JsValue> {
    let doc = st.borrow().doc.clone();
    let body = st.borrow().body.clone();
    body.set_text_content(Some(""));

    // Active bounties first
    bounties::render_section(st, &body, bnts_data, reqs_data)?;

    // Escrowed requests
    let r_card = el(&doc, "div", "card stack")?;
    add(
        &r_card,
        &el_text(&doc, "h3", "card-title", "Member requests")?,
    )?;
    let list = get_arr(reqs_data, "requests");
    if list.length() == 0 {
        add(
            &r_card,
            &el_text(&doc, "p", "field-hint", "No open requests.")?,
        )?;
    } else {
        let wrap = el(&doc, "div", "swarm-table-wrap")?;
        let table = el(&doc, "table", "swarm-table")?;
        let thead = el(&doc, "thead", "")?;
        let hr = el(&doc, "tr", "")?;
        for h in [
            "Title",
            "Points held",
            "Status",
            "Member notes (unverified)",
            "Expires",
        ] {
            add(&hr, &el_text(&doc, "th", "", h)?)?;
        }
        add(&thead, &hr)?;
        add(&table, &thead)?;
        let tb = el(&doc, "tbody", "")?;
        for item in list.iter() {
            let tr = el(&doc, "tr", "")?;
            add(
                &tr,
                &el_text(
                    &doc,
                    "td",
                    "sensitive-text",
                    &format!(
                        "{} ({})",
                        get_str(&item, "title"),
                        get_str(&item, "media_kind")
                    ),
                )?,
            )?;
            add(
                &tr,
                &el_text(&doc, "td", "mono", &fmt_mbp(get_num(&item, "escrow_mbp")))?,
            )?;
            let status = get_str(&item, "status");
            let s_td = el(&doc, "td", "")?;
            add(&s_td, &badge(&doc, "is-info", "●", &status)?)?;
            add(&tr, &s_td)?;
            let n_td = el(&doc, "td", "")?;
            add(
                &n_td,
                &el_text(
                    &doc,
                    "pre",
                    "swarm-fenced sensitive-text",
                    &get_str(&item, "fenced_peer_notes"),
                )?,
            )?;
            add(&tr, &n_td)?;
            add(
                &tr,
                &el_text(&doc, "td", "mono", &get_str(&item, "expires_at"))?,
            )?;
            add(&tb, &tr)?;
        }
        add(&table, &tb)?;
        add(&wrap, &table)?;
        add(&r_card, &wrap)?;
    }

    // Create Request (2-phase)
    let form = el(&doc, "div", "swarm-form-grid")?;
    let (tw, ti) = labeled_input(&doc, "Request title", "Title + year", "text")?;
    let kw = el(&doc, "label", "swarm-field")?;
    add(&kw, &el_text(&doc, "span", "", "Media type")?)?;
    let ki = el(&doc, "select", "input-sm")?;
    for &(value, name) in REPORT_REASONS {
        let option = el_text(&doc, "option", "", name)?;
        option.set_attribute("value", value)?;
        add(&ki, &option)?;
    }
    add(&kw, &ki)?;
    let (bw, bi) = labeled_input(
        &doc,
        "Points to offer (at least 1,000 BP)",
        "1000",
        "number",
    )?;
    bi.set_value("1000");
    bi.set_min("1000");
    bi.set_step("0.001");
    let (nw, ni) = labeled_textarea(&doc, "Notes (optional)", "Add any quality preferences")?;
    add(&form, &tw)?;
    add(&form, &kw)?;
    add(&form, &bw)?;
    add(&form, &nw)?;
    let st_cr = Rc::clone(st);
    add(
        &form,
        &btn_click(&doc, "btn sm primary", "Review request", move || {
            let title = ti.value().trim().to_string();
            let Some(milli) = super::pledge_milli_points(bi.value().trim()) else {
                set_status(
                    &st_cr,
                    "Enter at least 1,000 BP, with up to three decimal places.",
                );
                return;
            };
            if title.is_empty() {
                set_status(&st_cr, "Enter a request title");
                return;
            }
            let p = js_sys::Object::new();
            obj_set(&p, "title", JsValue::from_str(&title));
            obj_set(
                &p,
                "media_kind",
                JsValue::from_str(&get_str(ki.as_ref(), "value")),
            );
            obj_set(&p, "escrow_mbp", JsValue::from_f64(milli as f64));
            obj_set(&p, "notes", JsValue::from_str(ni.value().trim()));
            request_two_phase(Rc::clone(&st_cr), "/api/v1/swarm/requests", p);
        })?,
    )?;
    let create = crate::disclosure(&doc, "Request a title with points")?;
    add(&create, &el_text(&doc, "p", "field-hint",
       "Your points stay on hold for the request. Review the fee and reward before posting. Other members can read your notes.")?)?;
    add(&create, &form)?;
    add(&r_card, &create)?;
    add(&body, &r_card)?;

    // Flags & Review withdrawal
    let f_card = el(&doc, "div", "card stack")?;
    add(
        &f_card,
        &el_text(&doc, "h3", "card-title", "Reported releases")?,
    )?;
    let flags = get_arr(flgs_data, "flags");
    if flags.length() == 0 {
        add(
            &f_card,
            &el_text(&doc, "p", "field-hint", "No active flags.")?,
        )?;
    } else {
        for fl in flags.iter() {
            let row = el(&doc, "div", "swarm-tree-row")?;
            let info = el(&doc, "div", "flex wrap ai-c")?;
            let ih = get_str(&fl, "info_hash_v1");
            add(&info, &el_text(&doc, "span", "mono sensitive-text", &ih)?)?;
            add(
                &info,
                &badge(
                    &doc,
                    "is-warn",
                    "▲",
                    report_reason(&get_str(&fl, "reason_code")),
                )?,
            )?;
            add(
                &info,
                &el_text(&doc, "span", "field-hint", &get_str(&fl, "status"))?,
            )?;
            add(&row, &info)?;
            if crate::get_bool(&fl, "local_release") {
                let st_rt = Rc::clone(st);
                add(
                    &row,
                    &btn_click(&doc, "btn sm", "Review withdrawal", move || {
                        let p = js_sys::Object::new();
                        obj_set(&p, "info_hash_v1", JsValue::from_str(&ih));
                        request_two_phase(Rc::clone(&st_rt), "/api/v1/swarm/retract", p);
                    })?,
                )?;
            }
            add(&f_card, &row)?;
        }
    }
    let f_form = el(&doc, "div", "swarm-form-grid")?;
    let (fhw, fhi) = labeled_input(&doc, "Release info hash (40 characters)", "40-hex", "text")?;
    let frw = el(&doc, "label", "swarm-field")?;
    add(&frw, &el_text(&doc, "span", "", "What went wrong?")?)?;
    let fri = el(&doc, "select", "input-sm")?;
    for (value, name) in [
        ("bad_encode", "Poor video quality"),
        ("audio_quality", "Poor audio quality"),
        ("subtitle_quality", "Subtitle problem"),
        ("other_quality", "Other quality problem"),
    ] {
        let choice = el_text(&doc, "option", "", name)?;
        choice.set_attribute("value", value)?;
        add(&fri, &choice)?;
    }
    add(&frw, &fri)?;
    add(&f_form, &fhw)?;
    add(&f_form, &frw)?;
    let st_fl = Rc::clone(st);
    add(
        &f_form,
        &btn_click(&doc, "btn sm", "Review report", move || {
            let ih = fhi.value().trim().to_string();
            if ih.len() != 40 || !ih.bytes().all(|c| c.is_ascii_hexdigit()) {
                set_status(
                    &st_fl,
                    "Enter the 40 hexadecimal characters of the release info hash.",
                );
                return;
            }
            let p = js_sys::Object::new();
            obj_set(&p, "info_hash_v1", JsValue::from_str(&ih));
            obj_set(
                &p,
                "reason_code",
                JsValue::from_str(&get_str(fri.as_ref(), "value")),
            );
            request_two_phase(Rc::clone(&st_fl), "/api/v1/swarm/flags", p);
        })?,
    )?;
    let report = crate::disclosure(&doc, "Report a release problem")?;
    add(&report,&el_text(&doc,"p","field-hint",
        "Use the release’s 40-character torrent ID. Review the points held for this report before submitting.")?)?;
    add(&report, &f_form)?;
    add(&f_card, &report)?;
    add(&body, &f_card)?;

    Ok(())
}
