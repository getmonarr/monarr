//! Swarm Requests & Flags sub-panel (combined with Bounties inside the Bounties tab).

use crate::{
    add, api_json, badge, bounties, btn_click, el, el_text, fmt_mbp, get_arr, get_str, get_val,
    is_live, labeled_input, labeled_textarea, metric, now_hhmm, obj_set, request_two_phase,
    set_error, set_status, SwarmState,
};
use std::cell::RefCell;
use std::rc::Rc;
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::spawn_local;

const MEDIA_KINDS: &[(&str, &str)] = &[
    ("movie", "Movie"),
    ("tv", "TV series"),
    ("music", "Music"),
    ("book", "Book"),
    ("other", "Other"),
];

// The confirmation and the picker must describe the same reported problem.
const REPORT_REASONS: &[(&str, &str)] = &[
    ("bad_encode", "Poor video quality"),
    ("audio_quality", "Poor audio quality"),
    ("subtitle_quality", "Subtitle problem"),
    ("other_quality", "Other quality problem"),
];

pub(super) fn report_reason(code: &str) -> &str {
    if code == "manifest_mismatch" {
        return "Files differ from the release description";
    }
    REPORT_REASONS
        .iter()
        .find_map(|&(value, label)| (value == code).then_some(label))
        .unwrap_or("Other reported issue")
}

pub(crate) fn load(st: Rc<RefCell<SwarmState>>, epoch: u64) {
    spawn_local(async move {
        let reqs = api_json("GET", "/api/v1/swarm/requests", None)
            .await
            .ok()
            .filter(|v| js_sys::Array::is_array(&get_val(v, "requests")));
        if !is_live(&st, epoch) {
            return;
        }
        let bnts = api_json("GET", "/api/v1/swarm/bounties", None)
            .await
            .ok()
            .filter(|v| js_sys::Array::is_array(&get_val(v, "bounties")));
        if !is_live(&st, epoch) {
            return;
        }
        let flgs = api_json("GET", "/api/v1/swarm/flags", None)
            .await
            .ok()
            .filter(|v| js_sys::Array::is_array(&get_val(v, "flags")));
        if !is_live(&st, epoch) {
            return;
        }
        if reqs.is_none() && bnts.is_none() && flgs.is_none() {
            set_error(&st, "Could not load requests and rewards. Check your connection and administrator access.");
            return;
        }
        let _ = render(&st, reqs.as_ref(), bnts.as_ref(), flgs.as_ref());
        set_status(&st, &now_hhmm());
    });
}

fn render(
    st: &Rc<RefCell<SwarmState>>,
    reqs_data: Option<&JsValue>,
    bnts_data: Option<&JsValue>,
    flgs_data: Option<&JsValue>,
) -> Result<(), JsValue> {
    let doc = st.borrow().doc.clone();
    let body = st.borrow().body.clone();
    body.set_text_content(Some(""));

    // Escrowed requests
    let r_card = el(&doc, "div", "card stack")?;
    add(
        &r_card,
        &el_text(&doc, "h3", "card-title", "Member requests")?,
    )?;
    let list = reqs_data
        .map(|v| get_arr(v, "requests"))
        .unwrap_or_else(js_sys::Array::new);
    let entries = el(&doc, "div", "stack")?;
    if reqs_data.is_none() {
        add(
            &entries,
            &el_text(
                &doc,
                "p",
                "banner warn",
                "Requests unavailable. Refresh to check existing requests before posting.",
            )?,
        )?;
    } else if list.length() == 0 {
        add(
            &entries,
            &el_text(&doc, "p", "field-hint", "No open requests.")?,
        )?;
    } else {
        add(
            &entries,
            &el_text(
                &doc,
                "p",
                "field-hint",
                "Other members wrote these notes. Treat them as unverified text.",
            )?,
        )?;
        let wrap = el(&doc, "div", "swarm-table-wrap")?;
        let table = el(&doc, "table", "swarm-table")?;
        let thead = el(&doc, "thead", "")?;
        let hr = el(&doc, "tr", "")?;
        for h in ["Title", "Points held", "Member notes", "Expires"] {
            add(&hr, &el_text(&doc, "th", "", h)?)?;
        }
        add(&thead, &hr)?;
        add(&table, &thead)?;
        let tb = el(&doc, "tbody", "")?;
        for item in list.iter() {
            let tr = el(&doc, "tr", "")?;
            let kind = get_str(&item, "media_kind");
            let label = MEDIA_KINDS
                .iter()
                .find_map(|&(value, label)| (kind == value).then_some(label))
                .unwrap_or("Other");
            let title = el(&doc, "td", "")?;
            add(
                &title,
                &el_text(
                    &doc,
                    "span",
                    "sensitive-text brk-all",
                    &format!("{} ({})", get_str(&item, "title"), label),
                )?,
            )?;
            if get_str(&item, "status") == "reopened" {
                add(&title, &badge(&doc, "is-info", "●", "Reopened")?)?;
            }
            add(&tr, &title)?;
            add(
                &tr,
                &el_text(&doc, "td", "mono", &metric(&item, "escrow_mbp", fmt_mbp))?,
            )?;
            let n_td = el(&doc, "td", "")?;
            let notes = get_str(&item, "fenced_peer_notes");
            if notes.is_empty() {
                n_td.set_text_content(Some("—"));
            } else {
                add(
                    &n_td,
                    &el_text(&doc, "pre", "swarm-fenced sensitive-text", &notes)?,
                )?;
            }
            add(&tr, &n_td)?;
            add(
                &tr,
                &el_text(&doc, "td", "mono", &get_str(&item, "expires_at"))?,
            )?;
            add(&tb, &tr)?;
        }
        add(&table, &tb)?;
        add(&wrap, &table)?;
        add(&entries, &wrap)?;
    }

    // Create Request (2-phase)
    let form = el(&doc, "div", "swarm-form-grid")?;
    let (tw, ti) = labeled_input(&doc, "Request title", "Title and year", "text")?;
    ti.set_class_name("input-sm sensitive-text");
    ti.set_attribute("autocomplete", "off")?;
    ti.set_attribute("spellcheck", "false")?;
    let kw = el(&doc, "label", "swarm-field")?;
    add(&kw, &el_text(&doc, "span", "", "Media type")?)?;
    let ki = el(&doc, "select", "input-sm")?;
    for &(value, name) in MEDIA_KINDS {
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
    ni.set_class_name("input-sm sensitive-text");
    ni.set_attribute("autocomplete", "off")?;
    ni.set_attribute("spellcheck", "false")?;
    add(&form, &tw)?;
    add(&form, &kw)?;
    add(&form, &bw)?;
    add(&form, &nw)?;
    let st_cr = Rc::clone(st);
    add(
        &form,
        &btn_click(&doc, "btn sm primary", "Review request", move || {
            let title = ti.value().trim().to_string();
            if title.is_empty() || title.len() > 512 {
                let _ = ti.focus();
                set_status(
                    &st_cr,
                    if title.is_empty() {
                        "Enter a request title."
                    } else {
                        "Shorten the request title to fit within 512 bytes."
                    },
                );
                return;
            }
            let Some(milli) = super::pledge_milli_points(bi.value().trim()) else {
                set_status(
                    &st_cr,
                    "Enter at least 1,000 BP, with up to three decimal places.",
                );
                let _ = bi.focus();
                return;
            };
            let notes = ni.value().trim().to_owned();
            if notes.chars().count() > 2048 {
                let _ = ni.focus();
                set_status(&st_cr, "Shorten the notes to 2,048 characters or fewer.");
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
            obj_set(&p, "notes", JsValue::from_str(&notes));
            request_two_phase(Rc::clone(&st_cr), "/api/v1/swarm/requests", p);
        })?,
    )?;
    let create = crate::disclosure(&doc, "Request a title with points")?;
    add(&create, &el_text(&doc, "p", "field-hint",
       "Members can read your title and notes. Leave out personal details. Posting puts points on hold. Review the fee and reward before confirming.")?)?;
    add(&create, &form)?;
    add(&r_card, &create)?;
    add(&r_card, &entries)?;
    add(&body, &r_card)?;
    if let Some(data) = bnts_data {
        bounties::render_section(st, &body, data, reqs_data)?;
    } else {
        add(
            &body,
            &el_text(
                &doc,
                "p",
                "banner warn",
                "Sharing rewards unavailable. Refresh to try again.",
            )?,
        )?;
    }

    // Flags & Review withdrawal
    let f_card = el(&doc, "div", "card stack")?;
    add(
        &f_card,
        &el_text(&doc, "h3", "card-title", "Reported releases")?,
    )?;
    let flags = flgs_data
        .map(|v| get_arr(v, "flags"))
        .unwrap_or_else(js_sys::Array::new);
    if flgs_data.is_none() {
        add(
            &f_card,
            &el_text(
                &doc,
                "p",
                "banner warn",
                "Reports unavailable. Refresh to check earlier reports.",
            )?,
        )?;
    } else if flags.length() == 0 {
        add(
            &f_card,
            &el_text(&doc, "p", "field-hint", "No reports yet.")?,
        )?;
    } else {
        for fl in flags.iter() {
            let row = el(&doc, "div", "swarm-tree-row")?;
            let info = el(&doc, "div", "flex wrap ai-c")?;
            let ih = get_str(&fl, "info_hash_v1");
            add(
                &info,
                &el_text(&doc, "span", "mono sensitive-text brk-all", &ih)?,
            )?;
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
    let (fhw, fhi) = labeled_input(
        &doc,
        "Release ID (info hash)",
        "40 letters and digits",
        "text",
    )?;
    fhi.set_class_name("input-sm sensitive-text mono");
    fhi.set_attribute("autocomplete", "off")?;
    fhi.set_attribute("spellcheck", "false")?;
    let frw = el(&doc, "label", "swarm-field")?;
    add(&frw, &el_text(&doc, "span", "", "What went wrong?")?)?;
    let fri = el(&doc, "select", "input-sm")?;
    for &(value, name) in REPORT_REASONS {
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
                    "Paste the 40-character release ID using 0–9 and A–F.",
                );
                let _ = fhi.focus();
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
    add(
        &report,
        &el_text(
            &doc,
            "p",
            "field-hint",
            "Reporting puts points on hold. Check the release ID and amount before confirming.",
        )?,
    )?;
    add(&report, &f_form)?;
    add(&f_card, &report)?;
    add(&body, &f_card)?;

    Ok(())
}
