//! Recursive Cluster Tree & Zero-Content Risk Telemetry panel (`depth 0..=4`).
//! Displays accountability topology and E_v / B_v ratios with zero media content.

use crate::{
    add, api_json, badge, btn_click, el, el_text, get_arr, get_bool, get_num, get_str, get_val,
    is_live, labeled_textarea, metric, now_hhmm, obj_set, request_two_phase, set_error, set_status,
    SwarmState,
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
    let clocks = el(&doc, "div", "swarm-clocks")?;
    for (k, v, hint) in [
        (
            "Topology Depth",
            metric(data, "max_depth", |v| format!("0–{v}")),
            "Zero-content trust tree",
        ),
        (
            "Nodes / Frozen",
            format!(
                "{} / {}",
                metric(&summary, "node_count", |v| v.to_string()),
                metric(&summary, "frozen_count", |v| v.to_string())
            ),
            "Total active & frozen",
        ),
        (
            "E_v / B_v",
            format!(
                "{} / {}",
                metric(&summary, "e_v", |v| v.to_string()),
                metric(&summary, "b_v", |v| v.to_string())
            ),
            "Effective strikes / base weight",
        ),
        (
            "Risk Ratio",
            metric(&summary, "risk_ratio", |v| format!("{v:.3}")),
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
        add(&list_card, &el_text(&doc, "p", "field-hint",
            "Paste a signed order or adoption certificate, then choose its member. Freezing stops new invites only. Adoption requires a new lease for this node.")?)?;
        let (wrap, signed) = labeled_textarea(
            &doc,
            "Signed order or certificate (JSON)",
            "Paste signed JSON",
        )?;
        signed.set_class_name("input-sm sensitive-text mono");
        signed.set_attribute("spellcheck", "false")?;
        add(&list_card, &wrap)?;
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
            let (tone, symbol) = match standing.to_ascii_lowercase().as_str() {
                "ok" | "active" => ("is-ok", "✓"),
                "caution" | "seed_only" => ("is-warn", "▲"),
                "revoked" => ("is-danger", "✕"),
                _ => ("is-info", "●"),
            };
            add(
                &top,
                &badge(
                    &doc,
                    tone,
                    symbol,
                    if standing.is_empty() {
                        "Unavailable"
                    } else {
                        &standing
                    },
                )?,
            )?;
            if get_bool(&edge, "invites_frozen") {
                add(&top, &badge(&doc, "is-warn", "❄", "Invites frozen")?)?;
            }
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
            for (label, field, endpoint) in [
                (
                    "Review invite freeze",
                    "order",
                    "/api/v1/swarm/subtree-freeze",
                ),
                ("Adopt", "certificate", "/api/v1/swarm/adopt"),
            ] {
                let target = member.clone();
                let state = Rc::clone(st);
                let input = signed.clone();
                add(
                    &acts,
                    &btn_click(&doc, "btn sm", label, move || {
                        let Some(document) =
                            js_sys::JSON::parse(input.value().trim()).ok().filter(|v| {
                                if field == "order" {
                                    !get_str(v, "signature_b64").is_empty()
                                        && get_str(&get_val(v, "payload"), "target_cert_id")
                                            == target
                                } else {
                                    get_arr(v, "witness_sigs").length() > 0
                                        && get_str(v, "adopted_member_cert_id") == target
                                }
                            })
                        else {
                            set_status(&state, "Paste signed JSON matching this member");
                            return;
                        };
                        let p = js_sys::Object::new();
                        obj_set(&p, "member_id", JsValue::from_str(&target));
                        obj_set(&p, field, document);
                        input.set_value("");
                        request_two_phase(Rc::clone(&state), endpoint, p);
                    })?,
                )?;
            }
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
    add(&grid, &el_text(&doc, "p", "field-hint",
        "Create a signed, single-use invite. Share it privately with the recipient after confirmation.")?)?;
    let st_inv = Rc::clone(st);
    add(
        &grid,
        &btn_click(&doc, "btn sm primary", "Preview Invite", move || {
            let p = js_sys::Object::new();
            obj_set(&p, "max_uses", JsValue::from_f64(1.0));
            request_two_phase(Rc::clone(&st_inv), "/api/v1/swarm/invites", p);
        })?,
    )?;
    add(&inv_card, &grid)?;
    add(&body, &inv_card)?;
    Ok(())
}
