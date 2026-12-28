//! Standing & Economy panel: tri-clock freshness, PoS wake margin, coarse
//! Ignition bucket, obligations, Cryo-Freeze, and voucher redemption.

use crate::{
    add, api_json, badge, btn_click, el, el_text, fmt_mbp, fmt_ttl, get_arr, get_bool, get_num,
    get_str, get_val, is_live, labeled_input, metric, now_hhmm, obj_set, request_two_phase,
    set_error, set_status, SwarmState,
};
use std::cell::RefCell;
use std::rc::Rc;
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::spawn_local;

pub(crate) fn load(st: Rc<RefCell<SwarmState>>, epoch: u64) {
    spawn_local(async move {
        let standing = api_json("GET", "/api/v1/swarm/standing", None).await;
        let ignition = api_json("GET", "/api/v1/swarm/ignition", None).await;
        let status = api_json("GET", "/api/v1/swarm/status", None).await;
        if !is_live(&st, epoch) {
            return;
        }
        match standing {
            Ok(data) => {
                let _ = render(&st, &data, ignition.ok().as_ref(), status.ok().as_ref());
                set_status(&st, &now_hhmm());
            }
            Err(e) => set_error(&st, &format!("Could not load standing: {e}")),
        }
        crate::repairs::load(st, epoch);
    });
}

fn clock_card(
    doc: &web_sys::Document,
    title: &str,
    value: &str,
    hint: &str,
) -> Result<web_sys::Element, JsValue> {
    let c = el(doc, "div", "swarm-clock")?;
    add(&c, &el_text(doc, "span", "field-hint", title)?)?;
    add(&c, &el_text(doc, "strong", "swarm-kpi", value)?)?;
    add(&c, &el_text(doc, "span", "field-hint", hint)?)?;
    Ok(c)
}

fn render(
    st: &Rc<RefCell<SwarmState>>,
    data: &JsValue,
    ignition: Option<&JsValue>,
    status: Option<&JsValue>,
) -> Result<(), JsValue> {
    let doc = st.borrow().doc.clone();
    let body = st.borrow().body.clone();
    body.set_text_content(Some(""));

    let state_code = get_num(data, "standing_state") as u8;
    let standing_lbl = {
        let s = get_str(data, "standing_label");
        if s.is_empty() {
            match state_code {
                0 => "Good Standing".to_string(),
                1 => "Caution".to_string(),
                _ => "Urgent".to_string(),
            }
        } else {
            s
        }
    };
    let (tone, sym) = match state_code {
        0 => ("is-ok", "✓"),
        1 => ("is-warn", "▲"),
        _ => ("is-danger", "✕"),
    };

    let head = el(&doc, "div", "flex wrap ai-c")?;
    add(&head, &badge(&doc, tone, sym, &standing_lbl)?)?;
    let p2p_online = status
        .and_then(|v| get_val(v, "peer_transport_available").as_bool())
        .or_else(|| get_val(data, "peer_transport_available").as_bool())
        .unwrap_or(false);
    if p2p_online {
        add(
            &head,
            &badge(&doc, "is-ok", "●", "Peer connections available")?,
        )?;
    } else {
        add(
            &head,
            &badge(
                &doc,
                "is-warn",
                "▲",
                "Peers offline · New transfers wait here",
            )?,
        )?;
    }
    if get_bool(data, "cryo_active") {
        add(
            &head,
            &badge(
                &doc,
                "is-info",
                "❄",
                "Downloads and automatic sharing paused",
            )?,
        )?;
    }
    if get_bool(data, "activation_proof_claimed") {
        add(&head, &badge(&doc, "is-ok", "●", "Activation verified")?)?;
    }
    add(&body, &head)?;

    let clocks = el(&doc, "div", "swarm-clocks")?;
    let primary = el(&doc, "div", "swarm-clocks")?;
    add(
        &primary,
        &clock_card(
            &doc,
            "Membership time left",
            &metric(data, "lease_ttl_secs", |n| fmt_ttl(n as i64)),
            "How long this device can participate",
        )?,
    )?;
    add(
        &clocks,
        &clock_card(
            &doc,
            "Connection key time left",
            &metric(data, "psk_ttl_secs", |n| fmt_ttl(n as i64)),
            "Time until peers need a new key",
        )?,
    )?;
    let sync_val = metric(data, "catalog_sync_age_secs", |n| {
        let age = n as i64;
        if age < 60 {
            format!("{age}s ago")
        } else {
            format!("{} ago", fmt_ttl(age))
        }
    });
    add(
        &clocks,
        &clock_card(
            &doc,
            "Last catalog update",
            &sync_val,
            "Time since the shared list was refreshed",
        )?,
    )?;
    add(
        &clocks,
        &clock_card(
            &doc,
            "Last sharing check",
            &metric(data, "pos_wake_margin_ms", |n| format!("{n} ms")),
            "Time left before the response deadline",
        )?,
    )?;
    let bucket = ignition
        .map(|v| get_str(v, "ignition_bucket"))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| get_str(data, "ignition_bucket"));
    let strikes_note = ignition
        .and_then(|v| get_val(v, "strikes_paused").as_bool())
        .map(|paused| {
            if paused {
                "Penalties are currently paused"
            } else {
                "Penalties are active"
            }
        })
        .unwrap_or("Estimated range");
    add(
        &clocks,
        &clock_card(
            &doc,
            "Activated members",
            if bucket.is_empty() {
                "Unavailable"
            } else {
                &bucket
            },
            strikes_note,
        )?,
    )?;
    add(
        &primary,
        &clock_card(
            &doc,
            "Available points",
            &fmt_mbp(get_num(data, "balance_mbp")),
            &format!(
                "Owed {} · {} withdrawals in 90 days",
                fmt_mbp(get_num(data, "unpaid_clawback_debt_mbp")),
                get_num(data, "self_retract_count_90d") as i64
            ),
        )?,
    )?;
    add(&body, &primary)?;
    let diagnostics = crate::disclosure(&doc, "Connection details and activity checks")?;
    add(&diagnostics, &clocks)?;
    add(&body, &diagnostics)?;

    // Obligations table
    let obs = get_arr(data, "obligations");
    let ob_card = el(&doc, "div", "card stack")?;
    add(
        &ob_card,
        &el_text(&doc, "h3", "card-title", "Files you agreed to share")?,
    )?;
    if obs.length() == 0 {
        add(
            &ob_card,
            &el_text(
                &doc,
                "p",
                "field-hint",
                "No files need to stay available right now.",
            )?,
        )?;
    } else {
        add(&ob_card, &el_text(&doc, "p", "field-hint",
            "Keep unfinished files available until the required sharing time is verified. Deadlines are shown in UTC.")?)?;
        let wrap = el(&doc, "div", "swarm-table-wrap")?;
        let table = el(&doc, "table", "swarm-table")?;
        let thead = el(&doc, "thead", "")?;
        let hr = el(&doc, "tr", "")?;
        for h in [
            "Release",
            "Status",
            "Time shared / required",
            "Deadline",
            "Last check",
        ] {
            add(&hr, &el_text(&doc, "th", "", h)?)?;
        }
        add(&thead, &hr)?;
        add(&table, &thead)?;
        let tb = el(&doc, "tbody", "")?;
        for item in obs.iter() {
            let tr = el(&doc, "tr", "")?;
            let title = get_str(&item, "release_title");
            let t_cell = el_text(&doc, "td", "sensitive-text", &title)?;
            add(&tr, &t_cell)?;
            let status = get_str(&item, "status");
            let (bt, bs, label) = match status.as_str() {
                "cleared" => ("is-ok", "✓", "Complete"),
                "waived_tombstone" => ("is-ok", "✓", "No longer required"),
                "seeding" | "active" => ("is-info", "●", "Keep available"),
                _ => ("is-warn", "▲", status.as_str()),
            };
            let s_td = el(&doc, "td", "")?;
            add(&s_td, &badge(&doc, bt, bs, label)?)?;
            add(&tr, &s_td)?;
            let duration = |n: f64| {
                if n <= 0.0 {
                    "0 min".into()
                } else {
                    fmt_ttl(n as i64)
                }
            };
            let ver = metric(&item, "verified_seed_secs", duration);
            let req = metric(&item, "required_seed_secs", duration);
            add(
                &tr,
                &el_text(&doc, "td", "mono", &format!("{ver} / {req}"))?,
            )?;
            add(
                &tr,
                &el_text(
                    &doc,
                    "td",
                    "mono",
                    &get_str(&item, "window_deadline_at")
                        .trim_end_matches('Z')
                        .replace('T', " "),
                )?,
            )?;
            add(
                &tr,
                &el_text(
                    &doc,
                    "td",
                    "mono",
                    &format!(
                        "Response {} · Transfer {}",
                        metric(&item, "last_pos_wake_ms", |n| format!("{n} ms")),
                        metric(&item, "last_pos_burst_ms", |n| format!("{n} ms"))
                    ),
                )?,
            )?;
            add(&tb, &tr)?;
        }
        add(&table, &tb)?;
        add(&wrap, &table)?;
        add(&ob_card, &wrap)?;
    }
    add(&body, &ob_card)?;

    // Cryo-Freeze + Voucher Redemption (2-phase)
    let actions = el(&doc, "div", "swarm-form-grid")?;

    let cryo_card = el(&doc, "div", "card stack")?;
    add(
        &cryo_card,
        &el_text(&doc, "h3", "card-title", "Pause new activity")?,
    )?;
    add(
        &cryo_card,
        &el_text(
            &doc,
            "p",
            "field-hint",
            "Pause downloads, checks and automatic sharing. Existing seeding obligations continue. Resume paused transfers individually after lifting the hold.",
        )?,
    )?;
    let enable = !get_bool(data, "cryo_active");
    let label = if enable {
        "Review pause"
    } else {
        "Review lifting the pause"
    };
    let st_cryo = Rc::clone(st);
    add(
        &cryo_card,
        &btn_click(&doc, "btn sm", label, move || {
            let p = js_sys::Object::new();
            obj_set(&p, "enabled", JsValue::from_bool(enable));
            request_two_phase(Rc::clone(&st_cryo), "/api/v1/swarm/cryo-freeze", p);
        })?,
    )?;
    add(&actions, &cryo_card)?;

    let v_card = el(&doc, "div", "card stack")?;
    let pending = get_bool(data, "has_pending_voucher")
        || status.is_some_and(|s| get_bool(s, "has_pending_voucher"));
    if pending {
        add(
            &v_card,
            &el_text(&doc, "h3", "card-title", "Voucher awaiting confirmation")?,
        )?;
        add(&v_card, &el_text(&doc, "p", "field-hint",
            "Check the previous redemption with the billing service before entering another voucher.")?)?;
        let st_rec = Rc::clone(st);
        add(
            &v_card,
            &btn_click(&doc, "btn sm", "Review voucher check", move || {
                let p = js_sys::Object::new();
                request_two_phase(Rc::clone(&st_rec), "/api/v1/swarm/vouchers/reconcile", p);
            })?,
        )?;
    } else {
        let voucher = crate::disclosure(&doc, "Redeem a voucher")?;
        add(&voucher, &el_text(&doc, "p", "field-hint",
            "Paste your code to review it. The field clears when you request a preview. Confirm separately to redeem.")?)?;
        let (vw, vi) = labeled_input(&doc, "Voucher token", "svch1.…", "password")?;
        add(&voucher, &vw)?;
        let st_v = Rc::clone(st);
        add(
            &voucher,
            &btn_click(&doc, "btn sm", "Review voucher", move || {
                let tok = vi.value();
                vi.set_value("");
                let trimmed = tok.trim();
                if trimmed.is_empty() {
                    set_status(&st_v, "Enter a voucher token first");
                    return;
                }
                let p = js_sys::Object::new();
                obj_set(&p, "voucher", JsValue::from_str(trimmed));
                request_two_phase(Rc::clone(&st_v), "/api/v1/swarm/vouchers/redeem", p);
            })?,
        )?;
        add(&v_card, &voucher)?;
    }
    add(&actions, &v_card)?;
    add(&body, &actions)?;

    Ok(())
}
