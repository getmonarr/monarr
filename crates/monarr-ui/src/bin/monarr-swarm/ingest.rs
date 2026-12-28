//! Ingest-to-Swarm & Auto-Share Policy panel: 4-wall isolation lock badge,
//! circuit breaker status, 2-phase policy updates, and dry-run batch preview.

use crate::{
    add, api_json, badge, btn_click, el, el_text, get_arr, get_bool, get_num, get_str, get_val,
    is_live, labeled_input, now_hhmm, obj_set, request_two_phase, set_error, set_status,
    SwarmState,
};
use std::cell::RefCell;
use std::rc::Rc;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::spawn_local;

pub(crate) fn load(st: Rc<RefCell<SwarmState>>, epoch: u64) {
    spawn_local(async move {
        let res = api_json("GET", "/api/v1/swarm/ingest/policy", None).await;
        if !is_live(&st, epoch) {
            return;
        }
        match res {
            Ok(v) => {
                let _ = render(&st, &v);
                set_status(&st, &now_hhmm());
            }
            Err(e) => set_error(&st, &format!("Could not load ingest policy: {e}")),
        }
    });
}

fn render(st: &Rc<RefCell<SwarmState>>, data: &JsValue) -> Result<(), JsValue> {
    let doc = st.borrow().doc.clone();
    let body = st.borrow().body.clone();
    body.set_text_content(Some(""));

    let head = el(&doc, "div", "flex wrap ai-c")?;
    add(
        &head,
        &badge(&doc, "is-ok", "🔒", "4-Wall BTN/PTP Isolation Lock Active")?,
    )?;
    let paused = get_str(data, "circuit_breaker_paused_reason");
    if paused.is_empty() {
        add(
            &head,
            &badge(&doc, "is-ok", "✓", "Circuit Breaker Healthy")?,
        )?;
    } else {
        add(
            &head,
            &badge(&doc, "is-danger", "✕", "Circuit Breaker Paused")?,
        )?;
    }
    add(&body, &head)?;

    if !paused.is_empty() {
        let banner = el(&doc, "div", "banner danger")?;
        banner.set_attribute("role", "alert")?;
        add(
            &banner,
            &el_text(
                &doc,
                "span",
                "sensitive-text",
                &format!("Auto-ingest paused: {paused}"),
            )?,
        )?;
        add(&body, &banner)?;
    }

    let recent = get_num(data, "recent_auto_publishes_1h") as i64;
    let max_hr = get_num(data, "max_auto_publishes_per_hour") as i64;
    let hard_max = get_num(data, "hard_max_auto_publishes_per_hour") as i64;
    let auto_pub = get_bool(data, "auto_publish_enabled");
    let auto_cs = get_bool(data, "auto_cross_seed_enabled");

    let clocks = el(&doc, "div", "swarm-clocks")?;
    for (title, val, hint) in [
        (
            "Auto-Publish",
            if auto_pub { "Enabled" } else { "Off (default)" },
            "Signed BEP-52 hybrid releases",
        ),
        (
            "Auto Cross-Seed",
            if auto_cs { "Enabled" } else { "Off (default)" },
            "O(1) pieces_root dedup",
        ),
        ("Hourly Publish Rate", "see cap", "Rolling 1h counter"),
    ] {
        let c = el(&doc, "div", "swarm-clock")?;
        add(&c, &el_text(&doc, "span", "field-hint", title)?)?;
        if val == "see cap" {
            add(
                &c,
                &el_text(
                    &doc,
                    "strong",
                    "swarm-kpi",
                    &format!("{recent} / {max_hr} (hard {hard_max})"),
                )?,
            )?;
        } else {
            add(&c, &el_text(&doc, "strong", "swarm-kpi", val)?)?;
        }
        add(&c, &el_text(&doc, "span", "field-hint", hint)?)?;
        add(&clocks, &c)?;
    }
    add(&body, &clocks)?;

    // Immutable walls list
    let walls = get_arr(data, "walls");
    if walls.length() > 0 {
        let wc = el(&doc, "div", "card stack")?;
        add(
            &wc,
            &el_text(&doc, "h3", "card-title", "Immutable Isolation Walls")?,
        )?;
        let row = el(&doc, "div", "flex wrap")?;
        for w in walls.iter() {
            let txt = w.as_string().unwrap_or_else(|| get_str(&w, "label"));
            if !txt.is_empty() {
                add(&row, &badge(&doc, "is-info", "✓", &txt)?)?;
            }
        }
        add(&wc, &row)?;
        add(&body, &wc)?;
    }

    // 2-phase policy update form
    let p_card = el(&doc, "div", "card stack")?;
    add(
        &p_card,
        &el_text(&doc, "h3", "card-title", "Automatic sharing rules")?,
    )?;
    let form = el(&doc, "div", "swarm-form-grid")?;
    let (cw, ci) = labeled_input(&doc, "Max auto-publishes/hr (1–10)", "10", "number")?;
    ci.set_value(&max_hr.max(0).to_string());
    let (hw, hi) = labeled_input(
        &doc,
        "Minimum height in pixels (blank for any)",
        "720",
        "number",
    )?;
    let min_h_val = get_val(data, "min_height_px");
    if let Some(n) = min_h_val.as_f64().filter(|n| n.is_finite()) {
        hi.set_value(&(n as i64).to_string());
    }
    let apw = el(&doc, "label", "swarm-check")?;
    let api: web_sys::HtmlInputElement = doc.create_element("input")?.unchecked_into();
    api.set_type("checkbox");
    api.set_checked(auto_pub);
    add(&apw, &api)?;
    add(&apw, &el_text(&doc, "span", "", "Auto-publish enabled")?)?;
    let acw = el(&doc, "label", "swarm-check")?;
    let aci: web_sys::HtmlInputElement = doc.create_element("input")?.unchecked_into();
    aci.set_type("checkbox");
    aci.set_checked(auto_cs);
    add(&acw, &aci)?;
    add(&acw, &el_text(&doc, "span", "", "Auto cross-seed enabled")?)?;
    add(&form, &cw)?;
    add(&form, &hw)?;
    add(&form, &apw)?;
    add(&form, &acw)?;
    let st_save = Rc::clone(st);
    add(
        &form,
        &btn_click(&doc, "btn sm primary", "Preview Policy Update", move || {
            let Some(cap) = ci
                .value()
                .trim()
                .parse::<u32>()
                .ok()
                .filter(|v| (1..=10).contains(v))
            else {
                set_status(&st_save, "Enter a limit of 1 to 10 releases per hour.");
                return;
            };
            let min_h = match hi.value().trim() {
                "" => 0,
                value => match value.parse::<u32>() {
                    Ok(v) => v,
                    Err(_) => {
                        set_status(
                            &st_save,
                            "Use a whole number of pixels, or leave the height blank.",
                        );
                        return;
                    }
                },
            };
            let p = js_sys::Object::new();
            obj_set(
                &p,
                "max_auto_publishes_per_hour",
                JsValue::from_f64(cap as f64),
            );
            obj_set(&p, "min_height_px", JsValue::from_f64(min_h as f64));
            obj_set(
                &p,
                "auto_publish_enabled",
                JsValue::from_bool(api.checked()),
            );
            obj_set(
                &p,
                "auto_cross_seed_enabled",
                JsValue::from_bool(aci.checked()),
            );
            request_two_phase(Rc::clone(&st_save), "/api/v1/swarm/ingest/policy", p);
        })?,
    )?;
    add(&p_card, &form)?;
    add(&body, &p_card)?;

    // Dry-run batch preview
    let prev_card = el(&doc, "div", "card stack")?;
    add(
        &prev_card,
        &el_text(&doc, "h3", "card-title", "Check what would be shared")?,
    )?;
    add(
        &prev_card,
        &el_text(
            &doc,
            "p",
            "field-hint",
            "Check imported files against the saved rules. This does not share anything or change your library.",
        )?,
    )?;
    let out = el(&doc, "div", "stack")?;
    let doc_c = doc.clone();
    let out_c = out.clone();
    let st_prev = Rc::clone(st);
    add(
        &prev_card,
        &btn_click(&doc, "btn sm", "Check imported files", move || {
            let epoch = st_prev.borrow().epoch;
            let p = js_sys::Object::new();
            obj_set(&p, "dry_run", JsValue::from_bool(true));
            let st_r = Rc::clone(&st_prev);
            let doc_r = doc_c.clone();
            let out_r = out_c.clone();
            set_status(&st_r, "Checking imported files…");
            spawn_local(async move {
                let res = api_json("POST", "/api/v1/swarm/ingest/preview", Some(&p)).await;
                if !is_live(&st_r, epoch) {
                    return;
                }
                out_r.set_text_content(Some(""));
                match res {
                    Ok(v) => {
                        let preview = get_val(&v, "preview");
                        let display_val = if preview.is_undefined() || preview.is_null() {
                            &v
                        } else {
                            &preview
                        };
                        if render_result(&doc_r, &out_r, display_val).is_err() {
                            set_status(&st_r, "The check returned incomplete results. Try again.");
                            return;
                        }
                        set_status(&st_r, &now_hhmm());
                    }
                    Err(e) => {
                        if let Ok(b) = el_text(
                            &doc_r,
                            "div",
                            "banner danger",
                            &format!("Preview failed: {e}"),
                        ) {
                            let _ = out_r.append_child(&b);
                        }
                        set_status(&st_r, "Preview failed");
                    }
                }
            });
        })?,
    )?;
    add(&prev_card, &out)?;
    add(&body, &prev_card)?;

    Ok(())
}

fn render_result(
    doc: &web_sys::Document,
    out: &web_sys::Element,
    value: &JsValue,
) -> Result<(), JsValue> {
    let rows = get_arr(value, "items");
    let count = rows.length();
    if get_val(value, "count").as_f64() != Some(count as f64)
        || !js_sys::Array::is_array(&get_val(value, "items"))
    {
        return Err(JsValue::NULL);
    }
    let card = el(doc, "div", "swarm-confirm")?;
    let details = el(doc, "details", "")?;
    add(
        &details,
        &el_text(doc, "summary", "", "File decisions and reasons")?,
    )?;
    let (mut publish, mut seed) = (0, 0);
    for row in rows.iter() {
        let what = match get_str(&row, "disposition").as_str() {
            "publish" => {
                publish += 1;
                "Publish"
            }
            "cross_seed" => {
                seed += 1;
                "Seed an existing release"
            }
            "skipped_disabled" => "Sharing disabled",
            "blocked_rate_cap" => "Hourly limit reached",
            "blocked_circuit_breaker" => "Sharing on hold",
            "blocked_exclusive_source" => "Exclusive source",
            "blocked_no_swarm" => "Sharing excluded",
            "blocked_unsafe_ext" => "File type excluded",
            "blocked_quality" => "Quality check failed",
            _ => "Not eligible",
        };
        let text = format!(
            "{} · {what} · {}",
            get_str(&row, "media_file_id"),
            get_str(&row, "reason")
        );
        add(&details, &el_text(doc, "p", "sensitive-text", &text)?)?;
    }
    let summary = if count == 0 {
        "No imported files to check.".into()
    } else {
        format!(
            "{count} checked · {publish} would publish · {seed} would cross-seed · {} excluded",
            count - publish - seed
        )
    };
    add(&card, &el_text(doc, "strong", "", &summary)?)?;
    if count > 0 {
        add(&card, &details)?;
    }
    add(out, &card)
}
