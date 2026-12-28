//! Re-enter with a read. A lost apply response must never trigger another write.
use super::*;

pub(crate) const ENDPOINT: &str = "/api/v1/swarm/file-repairs";

pub(crate) fn load(st: Rc<RefCell<SwarmState>>, epoch: u64) {
    spawn_local(async move {
        if !is_live(&st, epoch) {
            return;
        }
        let result = api_json("GET", ENDPOINT, None).await;
        if !is_live(&st, epoch) {
            return;
        }
        let doc = st.borrow().doc.clone();
        let body = st.borrow().body.clone();
        if let Ok(Some(old)) = body.query_selector(".swarm-repairs") {
            old.remove();
        }
        let data = match result {
            Ok(d) if js_sys::Array::is_array(&get_val(&d, "repairs")) => d,
            _ => {
                if let Ok(p) = el_text(
                    &doc,
                    "p",
                    "field-hint swarm-repairs",
                    "File repairs unavailable. Refresh before trying a rebuild.",
                ) {
                    let _ = body.prepend_with_node_1(&p);
                }
                return;
            }
        };
        let entries = get_arr(&data, "repairs");
        if entries.length() == 0 {
            return;
        }
        if let Ok(card) = render(&st, &data, entries) {
            let _ = body.prepend_with_node_1(&card);
        }
        if get_bool(&data, "busy") {
            let win = st.borrow().win.clone();
            let next = Closure::once_into_js(move || load(st, epoch));
            let _ = win
                .set_timeout_with_callback_and_timeout_and_arguments_0(next.unchecked_ref(), 3000);
        }
    });
}

fn render(
    st: &Rc<RefCell<SwarmState>>,
    data: &JsValue,
    entries: js_sys::Array,
) -> Result<Element, JsValue> {
    let doc = st.borrow().doc.clone();
    let card = el(&doc, "section", "card stack swarm-repairs")?;
    card.set_attribute("aria-live", "polite")?;
    add(&card, &el_text(&doc, "h3", "card-title", "File repairs")?)?;
    let history = disclosure(&doc, "Completed repairs")?;
    let mut done = 0;
    let frozen = get_bool(data, "frozen");
    if frozen {
        add(
            &card,
            &el_text(
                &doc,
                "p",
                "field-hint",
                "Mycelium is paused. Choose Resume new activity below before starting a repair.",
            )?,
        )?;
    }
    for item in entries.iter() {
        let entry = el(&doc, "div", "stack")?;
        let name = get_str(&item, "name");
        let status = get_str(&item, "repair_status");
        let note = get_str(&item, "message");
        let generation = get_str(&item, "generation");
        let hash = get_str(&item, "info_hash");
        let current = !generation.is_empty() && get_str(&item, "operation_id") == generation;
        let can = get_bool(&item, "can_rebuild")
            && !hash.is_empty()
            && !generation.is_empty()
            && !frozen
            && !get_bool(data, "busy");
        let completed = status == "finished" && current && !can;
        let msg = match status.as_str() {
            "running" if current => "Rebuilding and checking files. You can leave this page. Pause in Transfers to stop.",
            "finished" if completed => "Files rebuilt and checked. Sharing stays paused until you choose Resume in Transfers.",
            "failed" if current => "The last rebuild failed. Check the saved pieces and available space before trying again.",
            "interrupted" => "A restart interrupted the rebuild. Check the saved pieces before trying again.",
            "superseded" => "The transfer changed during the rebuild. Review the current files first.",
            _ if can => "Review the saved pieces, destination and free space before rebuilding files on this device.",
            _ if frozen || get_bool(data,"busy") => "The saved pieces are waiting.",
            _ => "Check the sharing folder and recheck the transfer.",
        };
        add(
            &entry,
            &el_text(
                &doc,
                "strong",
                "sensitive-text brk-all",
                if name.is_empty() {
                    "Private transfer"
                } else {
                    &name
                },
            )?,
        )?;
        add(&entry, &el_text(&doc, "p", "field-hint", msg)?)?;
        if status == "failed" && current && !note.is_empty() {
            let details = disclosure(&doc, "Rebuild error details")?;
            add(
                &details,
                &el_text(&doc, "p", "sensitive-text brk-all", &note)?,
            )?;
            add(&entry, &details)?;
        }
        if can {
            let st = Rc::clone(st);
            add(
                &entry,
                &btn_click(&doc, "btn sm", "Review rebuild", move || {
                    let payload = js_sys::Object::new();
                    obj_set(&payload, "info_hash", JsValue::from_str(&hash));
                    obj_set(&payload, "generation", JsValue::from_str(&generation));
                    request_two_phase(Rc::clone(&st), ENDPOINT, payload);
                })?,
            )?;
        }
        if completed {
            done += 1;
            add(&history, &entry)?;
        } else {
            add(&card, &entry)?;
        }
    }
    if done > 0 {
        if done == 1 {
            history.set_attribute("open", "")?;
        }
        add(&card, &history)?;
    }
    Ok(card)
}

fn bytes(n: f64, up: bool) -> String {
    let mut amount = n;
    let mut unit = "B";
    for next in ["KiB", "MiB", "GiB", "TiB"] {
        if amount < 1024.0 {
            break;
        }
        amount /= 1024.0;
        unit = next;
    }
    let value = if up {
        (amount * 100.0).ceil()
    } else {
        (amount * 100.0).floor()
    } / 100.0;
    format!("{value} {unit}")
}

pub(crate) fn preview_text(preview: &JsValue) -> String {
    let n = get_num(preview, "file_count") as usize;
    let size = bytes(get_num(preview, "required_bytes"), true);
    let free = get_val(preview, "free_bytes")
        .as_f64()
        .map(|v| format!("{} available", bytes(v, false)))
        .unwrap_or_else(|| "Free space unknown".into());
    let unit = if n == 1 { "file" } else { "files" };
    let name = get_str(preview, "name");
    let dest = get_str(preview, "destination");
    let action = if get_bool(preview, "can_rebuild") {
        "Mycelium checks the saved pieces and builds missing files locally. Existing files stay untouched. Sharing stays paused."
    } else {
        "Check the folder and free space, then review again. No files have changed."
    };
    format!("{name}\n{n} {unit} · Needs at least {size} · {free}\nSave to {dest}\n{action}")
}
