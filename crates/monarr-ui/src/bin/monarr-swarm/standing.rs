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
        add(&head, &badge(&doc, "is-ok", "●", "Live P2P Active")?)?;
    } else {
        add(
            &head,
            &badge(&doc, "is-warn", "▲", "Local Staging Only (P2P Offline)")?,
        )?;
    }
    if get_bool(data, "cryo_active") {
        add(&head, &badge(&doc, "is-info", "❄", "Cryo-Freeze Active")?)?;
    }
    if get_bool(data, "activation_proof_claimed") {
        add(&head, &badge(&doc, "is-ok", "●", "Activation Verified")?)?;
    }
    add(&body, &head)?;

    let clocks = el(&doc, "div", "swarm-clocks")?;
    add(
        &clocks,
        &clock_card(
            &doc,
            "Lease TTL",
            &metric(data, "lease_ttl_secs", |n| fmt_ttl(n as i64)),
            "Active capability window",
        )?,
    )?;
    add(
        &clocks,
        &clock_card(
            &doc,
            "PSK TTL",
            &metric(data, "psk_ttl_secs", |n| fmt_ttl(n as i64)),
            "Epoch key rotation margin",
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
        &clock_card(&doc, "Catalog Sync Age", &sync_val, "Merkle head freshness")?,
    )?;
    add(
        &clocks,
        &clock_card(
            &doc,
            "PoS Wake Margin",
            &metric(data, "pos_wake_margin_ms", |n| format!("{n} ms")),
            "Proof-of-Seeding headroom",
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
                "Strikes paused until ignition"
            } else {
                "Accountability active"
            }
        })
        .unwrap_or("Coarse ignition bucket");
    add(
        &clocks,
        &clock_card(
            &doc,
            "Ignition Bucket",
            if bucket.is_empty() {
                "Unavailable"
            } else {
                &bucket
            },
            strikes_note,
        )?,
    )?;
    add(
        &clocks,
        &clock_card(
            &doc,
            "Balance / Debt",
            &fmt_mbp(get_num(data, "balance_mbp")),
            &format!(
                "Debt: {} · Retracts/90d: {}",
                fmt_mbp(get_num(data, "unpaid_clawback_debt_mbp")),
                get_num(data, "self_retract_count_90d") as i64
            ),
        )?,
    )?;
    add(&body, &clocks)?;

    // Obligations table
    let obs = get_arr(data, "obligations");
    let ob_card = el(&doc, "div", "card stack")?;
    add(
        &ob_card,
        &el_text(&doc, "h3", "card-title", "Seeding Obligations")?,
    )?;
    if obs.length() == 0 {
        add(
            &ob_card,
            &el_text(&doc, "p", "field-hint", "No active seeding obligations.")?,
        )?;
    } else {
        let wrap = el(&doc, "div", "swarm-table-wrap")?;
        let table = el(&doc, "table", "swarm-table")?;
        let thead = el(&doc, "thead", "")?;
        let hr = el(&doc, "tr", "")?;
        for h in [
            "Release",
            "Status",
            "Verified",
            "Deadline",
            "PoS Wake / Burst",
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
            let (bt, bs) = if status == "cleared" || status == "waived_tombstone" {
                ("is-ok", "✓")
            } else {
                ("is-warn", "▲")
            };
            let s_td = el(&doc, "td", "")?;
            add(&s_td, &badge(&doc, bt, bs, &status)?)?;
            add(&tr, &s_td)?;
            let ver = get_num(&item, "verified_seed_secs") as i64;
            let req = get_num(&item, "required_seed_secs") as i64;
            add(
                &tr,
                &el_text(
                    &doc,
                    "td",
                    "mono",
                    &format!("{} / {}", fmt_ttl(ver), fmt_ttl(req)),
                )?,
            )?;
            add(
                &tr,
                &el_text(&doc, "td", "mono", &get_str(&item, "window_deadline_at"))?,
            )?;
            add(
                &tr,
                &el_text(
                    &doc,
                    "td",
                    "mono",
                    &format!(
                        "{} / {}",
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
        &el_text(&doc, "h3", "card-title", "Cryo-Freeze")?,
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
        "Preview Cryo-Freeze"
    } else {
        "Preview lifting hold"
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
    add(
        &v_card,
        &el_text(&doc, "h3", "card-title", "Redeem Voucher")?,
    )?;
    add(
        &v_card,
        &el_text(
            &doc,
            "p",
            "field-hint",
            "Input is masked and cleared immediately after dry-run preview submission.",
        )?,
    )?;
    let (vw, vi) = labeled_input(&doc, "Voucher token", "svch1.…", "password")?;
    add(&v_card, &vw)?;
    let st_v = Rc::clone(st);
    add(
        &v_card,
        &btn_click(&doc, "btn sm", "Preview Voucher", move || {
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
    let pending_nullifier = {
        let s = get_str(data, "pending_voucher_nullifier");
        if s.is_empty() {
            status
                .map(|v| get_str(v, "pending_voucher_nullifier"))
                .unwrap_or_default()
        } else {
            s
        }
    };
    if !pending_nullifier.is_empty() {
        add(
            &v_card,
            &badge(&doc, "is-warn", "▲", "Pending voucher reconciliation")?,
        )?;
        let masked_hint = if pending_nullifier.len() > 12 {
            format!("Pending ref: {}…", &pending_nullifier[..12])
        } else {
            format!("Pending ref: {pending_nullifier}")
        };
        add(
            &v_card,
            &el_text(&doc, "p", "field-hint sensitive-text", &masked_hint)?,
        )?;
    }
    let st_rec = Rc::clone(st);
    add(
        &v_card,
        &btn_click(&doc, "btn sm", "Reconcile Pending Voucher", move || {
            let p = js_sys::Object::new();
            request_two_phase(Rc::clone(&st_rec), "/api/v1/swarm/vouchers/reconcile", p);
        })?,
    )?;
    add(&actions, &v_card)?;
    add(&body, &actions)?;

    Ok(())
}
