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
            Ok(v) if js_sys::Array::is_array(&get_val(&v, "edges")) => {
                let _ = render(&st, &v);
                set_status(&st, &now_hhmm());
            }
            Ok(_) => set_error(&st, "The member list was unavailable. Refresh to try again."),
            Err(_) => set_error(&st, "Could not load members and invitations. Check your connection and administrator access."),
        }
    });
}

fn render(st: &Rc<RefCell<SwarmState>>, data: &JsValue) -> Result<(), JsValue> {
    let doc = st.borrow().doc.clone();
    let body = st.borrow().body.clone();
    body.set_text_content(Some(""));

    let edges = get_arr(data, "edges");
    let local = edges.iter().find(|edge| get_bool(edge, "is_local"));
    let invite = el(&doc, "div", "card stack")?;
    add(
        &invite,
        &el_text(&doc, "h3", "card-title", "Invite a member")?,
    )?;
    let blocked = match local.as_ref() {
        Some(edge) if get_bool(edge, "invites_frozen") => Some("New invitations are paused for this device. Existing memberships stay active."),
        Some(edge) if get_num(edge, "tree_depth") >= 4.0 => Some("This membership has reached the invitation depth limit. Ask your sponsor to invite the new member."),
        None if edges.length() == 0 => Some("Check Status & repairs for enrollment. This device needs an active membership and permission to invite."),
        _ => None,
    };
    if let Some(message) = blocked {
        add(&invite, &el_text(&doc, "p", "field-hint", message)?)?;
    } else {
        add(&invite, &el_text(&doc, "p", "field-hint", "Review the expiry time before confirming. Share the single-use invitation privately with the intended member.")?)?;
        let st_inv = Rc::clone(st);
        add(
            &invite,
            &btn_click(&doc, "btn sm primary", "Review invitation", move || {
                let p = js_sys::Object::new();
                obj_set(&p, "max_uses", JsValue::from_f64(1.0));
                request_two_phase(Rc::clone(&st_inv), "/api/v1/swarm/invites", p);
            })?,
        )?;
    }
    add(&body, &invite)?;
    let summary = get_val(data, "summary");
    let summary_line = format!(
        "Members shown {} · Members with invitations paused {}",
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
        return add(&body, &list_card);
    }
    let paperwork = crate::disclosure(&doc, "Enter a signed order or sponsor certificate")?;
    add(&paperwork, &el_text(&doc, "p", "field-hint",
            "Choose the member named in the signed document. A freeze blocks invitations from that member and their branch. A sponsor change applies only to this device and requires membership renewal.")?)?;
    let target_label = el(&doc, "label", "swarm-field")?;
    add(
        &target_label,
        &el_text(&doc, "span", "", "Member named in the document")?,
    )?;
    let target = el(&doc, "select", "input-sm sensitive-text")?;
    add(&target_label, &target)?;
    add(&paperwork, &target_label)?;
    let (wrap, signed) = labeled_textarea(
        &doc,
        "Signed order or certificate (JSON)",
        "Paste signed JSON",
    )?;
    signed.set_class_name("input-sm sensitive-text mono");
    signed.set_attribute("spellcheck", "false")?;
    signed.set_attribute("autocomplete", "off")?;
    add(&paperwork, &wrap)?;
    for edge in edges.iter() {
        let depth = (get_num(&edge, "tree_depth") as i64).clamp(0, 4);
        let row = el(&doc, "div", &format!("swarm-tree-row swarm-depth-{depth}"))?;
        let member = get_str(&edge, "member_id");
        let own = get_bool(&edge, "is_local");
        if !member.is_empty() {
            let name = if own {
                format!("This device · {member}")
            } else {
                member.clone()
            };
            let opt = el_text(&doc, "option", "", &name)?;
            opt.set_attribute("value", &member)?;
            if own {
                opt.set_attribute("selected", "")?;
            }
            add(&target, &opt)?;
        }
        let parent = get_str(&edge, "parent_id");
        let standing = get_str(&edge, "standing");
        let left = el(&doc, "div", "stack")?;
        let top = el(&doc, "div", "flex wrap ai-c")?;
        if own {
            add(&top, &el_text(&doc, "strong", "", "This device")?)?;
        }
        add(
            &top,
            &el_text(&doc, "strong", "mono sensitive-text brk-all", &member)?,
        )?;
        let (tone, symbol, label) = match standing.to_ascii_lowercase().as_str() {
            "ok" | "active" => ("is-ok", "✓", "Active"),
            "caution" => ("is-warn", "▲", "Needs attention"),
            "seed_only" => ("is-warn", "▲", "Sharing only"),
            "restricted_access" => ("is-warn", "▲", "Restricted access"),
            "frozen" => ("is-warn", "▲", "Paused"),
            "revoked" => ("is-danger", "✕", "Membership revoked"),
            "expired" => ("is-warn", "▲", "Membership expired"),
            _ => ("is-info", "●", "Status unavailable"),
        };
        add(&top, &badge(&doc, tone, symbol, label)?)?;
        if get_bool(&edge, "invites_frozen") {
            add(&top, &badge(&doc, "is-warn", "❄", "Invitations paused")?)?;
        }
        add(
            &top,
            &el_text(&doc, "span", "field-hint", &format!("Level {depth}"))?,
        )?;
        add(&left, &top)?;
        let meta = if parent.is_empty() {
            "No inviter listed".to_string()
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
            &el_text(
                &doc,
                "span",
                "field-hint mono sensitive-text brk-all",
                &meta_full,
            )?,
        )?;
        add(&row, &left)?;
        add(&list_card, &row)?;
    }
    add(&body, &list_card)?;
    let admin = el(&doc, "div", "card stack")?;
    add(
        &admin,
        &el_text(&doc, "h3", "card-title", "Signed changes")?,
    )?;
    add(
        &admin,
        &el_text(
            &doc,
            "p",
            "field-hint",
            "Use these controls only if you received a signed document. Keep its contents private.",
        )?,
    )?;
    add(&admin, &paperwork)?;
    let local_id = local
        .as_ref()
        .map(|v| get_str(v, "member_id"))
        .unwrap_or_default();
    let has_children = !local_id.is_empty()
        && edges
            .iter()
            .any(|edge| get_str(&edge, "parent_id") == local_id);
    if has_children {
        add(&admin, &el_text(&doc, "p", "field-hint",
                "This device can’t change sponsors while other members are linked directly below it.")?)?;
    }
    let acts = el(&doc, "div", "flex wrap")?;
    for (label, field, endpoint) in [
        (
            "Review invite freeze",
            "order",
            "/api/v1/swarm/subtree-freeze",
        ),
        ("Review new sponsor", "certificate", "/api/v1/swarm/adopt"),
    ] {
        if field == "certificate" && local_id.is_empty() {
            continue;
        }
        if field == "certificate" && has_children {
            let disabled = el_text(&doc, "button", "btn sm", label)?;
            disabled.set_attribute("disabled", "")?;
            add(&acts, &disabled)?;
            continue;
        }
        let paperwork = paperwork.clone();
        let target = target.clone();
        let own = local_id.clone();
        let state = Rc::clone(st);
        let input = signed.clone();
        add(
            &acts,
            &btn_click(&doc, "btn sm", label, move || {
                let target = get_str(target.as_ref(), "value");
                if target.is_empty() || (field == "certificate" && target != own) {
                    let _ = paperwork.set_attribute("open", "");
                    set_status(&state, "Select this device to review a sponsor change.");
                    return;
                }
                let Some(document) = js_sys::JSON::parse(input.value().trim()).ok().filter(|v| {
                    if field == "order" {
                        !get_str(v, "signature_b64").is_empty()
                            && get_str(&get_val(v, "payload"), "target_cert_id") == target
                    } else {
                        get_arr(v, "witness_sigs").length() > 0
                            && get_str(v, "adopted_member_cert_id") == target
                    }
                }) else {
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
    add(&admin, &acts)?;
    add(&body, &admin)
}
