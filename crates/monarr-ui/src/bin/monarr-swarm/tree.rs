//! Recursive Cluster Tree & Zero-Content Risk Telemetry panel (`depth 0..=4`).
//! Displays accountability topology and E_v / B_v ratios with zero media content.

use crate::{
    add, api_json, badge, btn_click, el, el_text, get_arr, get_num, get_str, get_val, is_live,
    labeled_input, now_hhmm, obj_set, request_two_phase, set_error, set_status, SwarmState,
};
use std::cell::RefCell;
use std::rc::Rc;
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::spawn_local;

pub(crate) fn load(st: Rc<RefCell<SwarmState>>, epoch: u64) {
    spawn_local(async move {
        let res = api_json("GET", "/api/v1/swarm/tree", None).await;
        if !is_live(&st, epoch) {
            return;
        }
        match res {
            Ok(v) => {
                let _ = render(&st, &v);
                set_status(&st, &now_hhmm());
            }
            Err(e) => set_error(&st, &format!("Could not load cluster tree: {e}")),
        }
    });
}

fn render(st: &Rc<RefCell<SwarmState>>, data: &JsValue) -> Result<(), JsValue> {
    let doc = st.borrow().doc.clone();
    let body = st.borrow().body.clone();
    body.set_text_content(Some(""));

    let summary = get_val(data, "summary");
    let max_depth = get_num(data, "max_depth") as i64;
    let clocks = el(&doc, "div", "swarm-clocks")?;
    for (k, v, hint) in [
        (
            "Topology Depth",
            format!("0..={max_depth}"),
            "Zero-content trust tree",
        ),
        (
            "Nodes / Frozen",
            format!(
                "{} / {}",
                get_num(&summary, "node_count") as i64,
                get_num(&summary, "frozen_count") as i64
            ),
            "Total active & frozen",
        ),
        (
            "E_v / B_v",
            format!(
                "{} / {}",
                get_num(&summary, "e_v") as i64,
                get_num(&summary, "b_v") as i64
            ),
            "Effective strikes / base weight",
        ),
        (
            "Risk Ratio",
            format!("{:.3}", get_num(&summary, "risk_ratio")),
            "Subtree risk score",
        ),
    ] {
        let c = el(&doc, "div", "swarm-clock")?;
        add(&c, &el_text(&doc, "span", "field-hint", k)?)?;
        add(&c, &el_text(&doc, "strong", "swarm-kpi", &v)?)?;
        add(&c, &el_text(&doc, "span", "field-hint", hint)?)?;
        add(&clocks, &c)?;
    }
    add(&body, &clocks)?;

    let edges = get_arr(data, "edges");
    let list_card = el(&doc, "div", "card stack")?;
    add(
        &list_card,
        &el_text(
            &doc,
            "h3",
            "card-title",
            "Recursive Cluster Tree (Zero-Content)",
        )?,
    )?;
    if edges.length() == 0 {
        add(
            &list_card,
            &el_text(&doc, "p", "field-hint", "No cluster edges recorded yet.")?,
        )?;
    } else {
        for edge in edges.iter() {
            let depth = (get_num(&edge, "tree_depth") as i64).clamp(0, 4);
            let row = el(&doc, "div", &format!("swarm-tree-row swarm-depth-{depth}"))?;
            let member = get_str(&edge, "member_id");
            let parent = get_str(&edge, "parent_id");
            let standing = get_str(&edge, "standing");
            let left = el(&doc, "div", "stack")?;
            let top = el(&doc, "div", "flex wrap ai-c")?;
            add(
                &top,
                &el_text(&doc, "strong", "mono sensitive-text", &member)?,
            )?;
            add(
                &top,
                &badge(
                    &doc,
                    if standing == "frozen" {
                        "is-danger"
                    } else if standing == "caution" {
                        "is-warn"
                    } else {
                        "is-ok"
                    },
                    if standing == "frozen" {
                        "✕"
                    } else if standing == "caution" {
                        "▲"
                    } else {
                        "✓"
                    },
                    if standing.is_empty() { "ok" } else { &standing },
                )?,
            )?;
            add(
                &top,
                &el_text(&doc, "span", "field-hint", &format!("depth {depth}"))?,
            )?;
            add(&left, &top)?;
            let meta = if parent.is_empty() {
                "root node".to_string()
            } else {
                format!("parent: {parent}")
            };
            let bv_excl = get_str(&edge, "bv_exclusion_until");
            let meta_full = if bv_excl.is_empty() {
                meta
            } else {
                format!("{meta} · B_v excl until {bv_excl}")
            };
            add(
                &left,
                &el_text(&doc, "span", "field-hint mono sensitive-text", &meta_full)?,
            )?;
            add(&row, &left)?;

            let acts = el(&doc, "div", "flex wrap")?;
            let m_fr = member.clone();
            let st_fr = Rc::clone(st);
            add(
                &acts,
                &btn_click(&doc, "btn sm", "Freeze Subtree", move || {
                    let p = js_sys::Object::new();
                    obj_set(&p, "target_member_id", JsValue::from_str(&m_fr));
                    request_two_phase(Rc::clone(&st_fr), "/api/v1/swarm/subtree-freeze", p);
                })?,
            )?;
            let m_ad = member;
            let st_ad = Rc::clone(st);
            add(
                &acts,
                &btn_click(&doc, "btn sm", "Adopt", move || {
                    let p = js_sys::Object::new();
                    obj_set(&p, "target_member_id", JsValue::from_str(&m_ad));
                    request_two_phase(Rc::clone(&st_ad), "/api/v1/swarm/adopt", p);
                })?,
            )?;
            add(&row, &acts)?;
            add(&list_card, &row)?;
        }
    }
    add(&body, &list_card)?;

    // Invite (2-phase)
    let inv_card = el(&doc, "div", "card stack")?;
    add(
        &inv_card,
        &el_text(&doc, "h3", "card-title", "Issue Invite")?,
    )?;
    let grid = el(&doc, "div", "swarm-form-grid")?;
    let (mw, mi) = labeled_input(&doc, "Target CAPMail / handle", "user@example", "text")?;
    add(&grid, &mw)?;
    let st_inv = Rc::clone(st);
    add(
        &grid,
        &btn_click(&doc, "btn sm primary", "Preview Invite", move || {
            let handle = mi.value().trim().to_string();
            if handle.is_empty() {
                set_status(&st_inv, "Enter a recipient handle");
                return;
            }
            let p = js_sys::Object::new();
            obj_set(&p, "recipient", JsValue::from_str(&handle));
            request_two_phase(Rc::clone(&st_inv), "/api/v1/swarm/invites", p);
        })?,
    )?;
    add(&inv_card, &grid)?;
    add(&body, &inv_card)?;
    Ok(())
}
