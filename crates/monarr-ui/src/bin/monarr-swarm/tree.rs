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
    let summary_line = format!(
        "Members shown {} · Invitations frozen for {}",
        metric(&summary, "node_count", |v| v.to_string()),
        metric(&summary, "frozen_count", |v| v.to_string())
    );
    add(&body, &el_text(&doc, "p", "field-hint", &summary_line)?)?;
    if get_val(&summary, "risk_ratio").as_f64().is_some() {
        let details = crate::disclosure(&doc, "Branch risk details")?;
        let evidence = format!(
            "Risk score {} · Effective strikes {} · Base weight {}",
            metric(&summary, "risk_ratio", |v| format!("{v:.3}")),
            metric(&summary, "e_v", |v| v.to_string()),
            metric(&summary, "b_v", |v| v.to_string())
        );
        add(&details, &el_text(&doc, "p", "field-hint", &evidence)?)?;
        add(&body, &details)?;
    }
    let edges = get_arr(data, "edges");
    let list_card = el(&doc, "div", "card stack")?;
    add(
        &list_card,
        &el_text(&doc, "h3", "card-title", "Who invited whom")?,
    )?;
    if edges.length() == 0 {
        add(
            &list_card,
            &el_text(&doc, "p", "field-hint", "No invitation links yet.")?,
        )?;
    } else {
        let paperwork =
            crate::disclosure(&doc, "Use a signed invitation order or sponsor certificate")?;
        add(&paperwork, &el_text(&doc, "p", "field-hint",
            "Paste the signed document, then select the matching member. A freeze blocks new invitations only. Changing this device’s sponsor requires a new membership lease.")?)?;
        let (wrap, signed) = labeled_textarea(
            &doc,
            "Signed order or certificate (JSON)",
            "Paste signed JSON",
        )?;
        signed.set_class_name("input-sm sensitive-text mono");
        signed.set_attribute("spellcheck", "false")?;
        add(&paperwork, &wrap)?;
        add(&list_card, &paperwork)?;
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
                &el_text(&doc, "span", "field-hint", &format!("Level {depth}"))?,
            )?;
            add(&left, &top)?;
            let meta = if parent.is_empty() {
                "First member".to_string()
            } else {
                format!("Invited by {parent}")
            };
            let bv_excl = get_str(&edge, "bv_exclusion_until");
            let meta_full = if bv_excl.is_empty() {
                meta
            } else {
                format!("{meta} · Excluded from the branch weight until {bv_excl}")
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
                ("Review new sponsor", "certificate", "/api/v1/swarm/adopt"),
            ] {
                if field == "certificate" && !get_bool(&edge, "is_local") {
                    continue;
                }
                let paperwork = paperwork.clone();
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
                            let _ = paperwork.set_attribute("open", "");
                            let _ = input.focus();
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
        &el_text(&doc, "h3", "card-title", "Invite a member")?,
    )?;
    let grid = el(&doc, "div", "swarm-form-grid")?;
    add(&grid, &el_text(&doc, "p", "field-hint",
        "Create a signed, single-use invite. Share it privately with the recipient after confirmation.")?)?;
    let st_inv = Rc::clone(st);
    add(
        &grid,
        &btn_click(&doc, "btn sm primary", "Review invitation", move || {
            let p = js_sys::Object::new();
            obj_set(&p, "max_uses", JsValue::from_f64(1.0));
            request_two_phase(Rc::clone(&st_inv), "/api/v1/swarm/invites", p);
        })?,
    )?;
    add(&inv_card, &grid)?;
    add(&body, &inv_card)?;
    Ok(())
}
