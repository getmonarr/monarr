//! Standing & Economy panel: tri-clock freshness, PoS wake margin, coarse
//! Ignition bucket, obligations, Cryo-Freeze, and voucher redemption.

use crate::{
    add, api_json, badge, btn_click, el, el_text, fmt_mbp, fmt_ttl, get_arr, get_bool, get_str,
    get_val, is_live, labeled_input, metric, now_hhmm, obj_set, request_two_phase, set_error,
    set_status, SwarmState,
};
use std::cell::RefCell;
use std::rc::Rc;
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::spawn_local;

pub(crate) fn load(st: Rc<RefCell<SwarmState>>, epoch: u64) {
    spawn_local(async move {
        let standing = api_json("GET", "/api/v1/swarm/standing", None).await;
        if !is_live(&st, epoch) {
            return;
        }
        match standing {
            Ok(data) => {
                let status = if get_val(&data, "peer_transport_available").as_bool().is_none() {
                    api_json("GET", "/api/v1/swarm/status", None).await.ok()
                } else {
                    None
                };
                if !is_live(&st, epoch) {
                    return;
                }
                let _ = render(&st, &data, status.as_ref());
                set_status(&st, &now_hhmm());
            }
            Err(_) => set_error(&st, "Could not load membership status. Check the server connection and administrator access."),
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

// This optional read can contact a hosted service. Keep it separate from
// loading membership, local transfers and repairs.
fn member_estimate(doc: &web_sys::Document) -> Result<web_sys::Element, JsValue> {
    let group = el(doc, "div", "stack")?;
    add(&group, &el_text(doc, "p", "field-hint",
        "This optional check contacts the configured billing service for a network-wide estimate.")?)?;
    let result = el(doc, "div", "field-hint")?;
    result.set_attribute("role", "status")?;
    let output = result.clone();
    add(
        &group,
        &btn_click(doc, "btn sm", "Check member estimate", move || {
            if result.has_attribute("aria-busy") {
                return;
            }
            let _ = result.set_attribute("aria-busy", "true");
            result.set_text_content(Some("Checking member estimate…"));
            let result = result.clone();
            spawn_local(async move {
                let reply = api_json("GET", "/api/v1/swarm/ignition", None).await;
                let message = match reply {
                    Ok(data) => {
                        let bucket = get_str(&data, "ignition_bucket");
                        let estimate = match bucket.as_str() {
                            "Ignited" => "Member threshold reached".into(),
                            "" => "Member estimate unavailable".into(),
                            _ => format!("Activated members · {bucket}"),
                        };
                        match get_val(&data, "strikes_paused").as_bool() {
                            Some(true) => format!("{estimate} · Penalties paused"),
                            Some(false) => format!("{estimate} · Penalties active"),
                            None => estimate,
                        }
                    }
                    Err(_) => "The billing service could not provide an estimate.".into(),
                };
                result.set_text_content(Some(&message));
                let _ = result.remove_attribute("aria-busy");
            });
        })?,
    )?;
    add(&group, &output)?;
    Ok(group)
}

fn render(
    st: &Rc<RefCell<SwarmState>>,
    data: &JsValue,
    status: Option<&JsValue>,
) -> Result<(), JsValue> {
    let doc = st.borrow().doc.clone();
    let body = st.borrow().body.clone();
    body.set_text_content(Some(""));

    let state_code = get_val(data, "standing_state").as_f64().map(|n| n as u8);
    let standing_lbl = {
        let s = get_str(data, "standing_label");
        if s.is_empty() {
            match state_code {
                Some(0) => "Good standing".to_string(),
                Some(1) => "Check membership".to_string(),
                Some(2) => "Needs attention".to_string(),
                _ => "Membership status unavailable".to_string(),
            }
        } else {
            s
        }
    };
    let (tone, sym) = match state_code {
        Some(0) => ("is-ok", "✓"),
        Some(2) => ("is-danger", "✕"),
        _ => ("is-warn", "▲"),
    };

    let head = el(&doc, "div", "flex wrap ai-c")?;
    let label = match standing_lbl.as_str() {
        "Epoch key unavailable" => "Connection key unavailable",
        "No active lease" if get_str(data, "lease_standing") == "SEED_ONLY" => "Sharing only",
        "No active lease" => "Membership inactive",
        "Paused" if !get_bool(data, "cryo_active") => "Automatic sharing paused",
        "Paused" => "Downloads and automatic sharing paused",
        _ => &standing_lbl,
    };
    add(&head, &badge(&doc, tone, sym, label)?)?;
    let p2p_online = status
        .and_then(|v| get_val(v, "peer_transport_available").as_bool())
        .or_else(|| get_val(data, "peer_transport_available").as_bool());
    let (tone, symbol, peer_label) = match p2p_online {
        Some(true) => ("is-ok", "●", "Peer connections available"),
        Some(false) => ("is-warn", "▲", "Peers offline · New transfers wait here"),
        None => ("is-info", "●", "Peer status unavailable"),
    };
    add(&head, &badge(&doc, tone, symbol, peer_label)?)?;
    let paused = get_bool(data, "cryo_active");
    if paused && standing_lbl != "Paused" {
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
    add(&body, &head)?;
    let guidance = match standing_lbl.as_str() {
        "Not enrolled" => "Ask your sponsor for an invitation. Enroll this device from the server’s Mycelium command line, then refresh. Keep the invitation private.",
        "No active lease" => "Renew this device’s membership with your sponsor before starting new transfers.",
        "Epoch key unavailable" => "Ask your network administrator for a current connection key, then refresh.",
        "Debt outstanding" => "Check the points owed below and review your sharing deadlines.",
        "Paused" if !paused => "Check Sharing rules to see why automatic sharing is paused.",
        _ => "",
    };
    if !guidance.is_empty() {
        add(&body, &el_text(&doc, "p", "field-hint", guidance)?)?;
    }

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
            "Response margin",
            &metric(data, "pos_wake_margin_ms", |n| format!("{n} ms")),
            "Time to spare at the last sharing check",
        )?,
    )?;
    add(
        &primary,
        &clock_card(
            &doc,
            "Available points",
            &metric(data, "balance_mbp", fmt_mbp),
            &format!(
                "Owed {} · {} withdrawals in 90 days",
                metric(data, "unpaid_clawback_debt_mbp", fmt_mbp),
                metric(data, "self_retract_count_90d", |n| n.to_string())
            ),
        )?,
    )?;
    if standing_lbl != "Not enrolled" {
        add(&body, &primary)?;
    }
    let diagnostics = crate::disclosure(&doc, "Connection details and activity checks")?;
    if get_bool(data, "activation_proof_claimed") {
        add(
            &diagnostics,
            &badge(&doc, "is-ok", "●", "Activation verified")?,
        )?;
    }
    add(&diagnostics, &clocks)?;
    add(&diagnostics, &member_estimate(&doc)?)?;

    // Obligations table
    let obs = get_arr(data, "obligations");
    let ob_card = el(&doc, "div", "card stack")?;
    add(
        &ob_card,
        &el_text(&doc, "h3", "card-title", "Files you agreed to share")?,
    )?;
    if !js_sys::Array::is_array(&get_val(data, "obligations")) {
        add(
            &ob_card,
            &el_text(
                &doc,
                "p",
                "field-hint",
                "Sharing requirements unavailable. Refresh before removing files.",
            )?,
        )?;
    } else if obs.length() == 0 {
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
            "Keep each file available until its required sharing time is verified. Deadlines use UTC.")?)?;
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
                "cleared" | "completed" => ("is-ok", "✓", "Complete"),
                "waived_tombstone" => ("is-ok", "✓", "No longer required"),
                "seeding" | "active" => ("is-info", "●", "Keep available"),
                "expired" | "overdue" => ("is-warn", "▲", "Deadline passed"),
                _ => ("is-warn", "▲", "Check sharing status"),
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
    if standing_lbl != "Not enrolled" || obs.length() > 0 {
        add(&body, &ob_card)?;
    }

    // Cryo-Freeze + Voucher Redemption (2-phase)
    let actions = el(&doc, "div", "swarm-form-grid")?;

    let cryo_card = crate::disclosure(
        &doc,
        if paused {
            "Resume new activity"
        } else {
            "Pause new activity"
        },
    )?;
    if paused {
        cryo_card.set_attribute("open", "")?;
    }
    add(
        &cryo_card,
        &el_text(
            &doc,
            "p",
            "field-hint",
            if paused {
                "Resuming allows new downloads, checks and automatic sharing. Resume each paused transfer separately."
            } else {
                "Pause downloads, checks and automatic sharing. You still need to share files you agreed to keep available."
            },
        )?,
    )?;
    let enable = !paused;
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
    if standing_lbl != "Not enrolled" || paused {
        add(&actions, &cryo_card)?;
    }

    let v_card = el(&doc, "div", "stack")?;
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
    } else if standing_lbl != "Not enrolled" {
        let voucher = crate::disclosure(&doc, "Redeem a voucher")?;
        add(&voucher, &el_text(&doc, "p", "field-hint",
            "Keep your code private. Preview clears this field. Confirm separately to send it to the billing service.")?)?;
        let (vw, vi) = labeled_input(&doc, "Voucher code", "svch1.…", "password")?;
        vi.set_attribute("autocomplete", "off")?;
        add(&voucher, &vw)?;
        let st_v = Rc::clone(st);
        add(
            &voucher,
            &btn_click(&doc, "btn sm", "Review voucher", move || {
                let tok = vi.value();
                vi.set_value("");
                let trimmed = tok.trim();
                if trimmed.is_empty() {
                    set_status(&st_v, "Enter a voucher code first.");
                    let _ = vi.focus();
                    return;
                }
                let p = js_sys::Object::new();
                obj_set(&p, "voucher", JsValue::from_str(trimmed));
                request_two_phase(Rc::clone(&st_v), "/api/v1/swarm/vouchers/redeem", p);
            })?,
        )?;
        add(&v_card, &voucher)?;
    }
    if pending || standing_lbl != "Not enrolled" {
        add(&actions, &v_card)?;
    }
    if pending || paused || standing_lbl != "Not enrolled" {
        add(&body, &actions)?;
    }
    add(&body, &diagnostics)?;

    Ok(())
}
