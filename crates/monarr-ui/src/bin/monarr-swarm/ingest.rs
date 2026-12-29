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
            Ok(v) if render(&st, &v).is_ok() => set_status(&st, &now_hhmm()),
            Ok(_) => set_error(
                &st,
                "Some sharing rules were missing. Refresh before editing.",
            ),
            Err(_) => set_error(
                &st,
                "Could not load sharing rules. Check your connection and administrator access.",
            ),
        }
    });
}

// Group equivalent source names. Avoid exposing arbitrary backend labels.
fn scope_list(data: &JsValue, key: &str) -> Result<String, JsValue> {
    if !js_sys::Array::is_array(&get_val(data, key)) {
        return Err(JsValue::NULL);
    }
    let mut names = Vec::new();
    for item in get_arr(data, key).iter() {
        let value = item.as_string().ok_or(JsValue::NULL)?;
        let name = match value.trim().to_ascii_lowercase().as_str() {
            "usenet" | "nzb" | "sabnzbd" | "nzbget" => "Usenet",
            "qbittorrent" => "qBittorrent",
            "local_import" => "Local imports",
            "movie" => "Movies",
            "tv" => "TV",
            _ => "Other",
        };
        if !names.contains(&name) {
            names.push(name);
        }
    }
    Ok(if names.is_empty() {
        "None".into()
    } else {
        names.join(", ")
    })
}

fn render(st: &Rc<RefCell<SwarmState>>, data: &JsValue) -> Result<(), JsValue> {
    // A missing policy field must never become a default the user can save.
    let sources = scope_list(data, "allowed_source_backends")?;
    let media = scope_list(data, "allowed_media_kinds")?;
    let height = get_val(data, "min_height_px");
    if get_val(data, "auto_publish_enabled").as_bool().is_none()
        || get_val(data, "auto_cross_seed_enabled").as_bool().is_none()
        || get_val(data, "max_auto_publishes_per_hour")
            .as_f64()
            .is_none()
        || !(height.is_null() || height.as_f64().is_some())
    {
        return Err(JsValue::NULL);
    }
    let doc = st.borrow().doc.clone();
    let body = st.borrow().body.clone();
    body.set_text_content(Some(""));

    let paused = get_str(data, "circuit_breaker_paused_reason");
    let frozen = paused == "cryo_freeze";
    if !paused.is_empty() {
        let banner = el(&doc, "div", "banner warn stack")?;
        banner.set_attribute("role", "alert")?;
        let notice = if frozen {
            "New sharing is paused. Choose Resume new activity in Status & repairs to restart it."
        } else {
            "New releases are on hold. Matching files can still be shared if enabled."
        };
        add(&banner, &el_text(&doc, "p", "", notice)?)?;
        if !frozen {
            let details = crate::disclosure(&doc, "Why publishing is on hold")?;
            add(
                &details,
                &el_text(&doc, "p", "sensitive-text brk-all", &paused)?,
            )?;
            add(&banner, &details)?;
        }
        add(&body, &banner)?;
    }

    let max_hr = get_num(data, "max_auto_publishes_per_hour") as i64;
    let recent = crate::metric(data, "recent_auto_publishes_1h", |n| {
        format!("{n} of {max_hr}")
    });
    let auto_pub = get_bool(data, "auto_publish_enabled");
    let auto_cs = get_bool(data, "auto_cross_seed_enabled");

    add(
        &body,
        &el_text(&doc, "h3", "card-title", "Saved sharing rules")?,
    )?;
    let mut scope = format!("Allowed sources · {sources}  /  Media · {media}");
    if js_sys::Array::is_array(&get_val(data, "allowed_tags")) {
        scope.push_str(if get_arr(data, "allowed_tags").length() == 0 {
            "  /  No eligible tags"
        } else {
            "  /  An allowed tag is required"
        });
    }
    add(&body, &el_text(&doc, "p", "field-hint", &scope)?)?;
    let clocks = el(&doc, "div", "swarm-clocks")?;
    for (title, val, hint) in [
        (
            "New releases",
            if !auto_pub {
                "Off"
            } else if paused.is_empty() {
                "On"
            } else {
                "Paused"
            },
            "Publish eligible imports with no existing match",
        ),
        (
            "Share matching files",
            if !auto_cs {
                "Off"
            } else if frozen {
                "Paused"
            } else {
                "On"
            },
            "Share an existing release when files match exactly",
        ),
        (
            "Published in the last 60 minutes",
            recent.as_str(),
            "Matching files do not count toward this limit",
        ),
    ] {
        let c = el(&doc, "div", "swarm-clock")?;
        add(&c, &el_text(&doc, "span", "field-hint", title)?)?;
        add(&c, &el_text(&doc, "strong", "swarm-kpi", val)?)?;
        add(&c, &el_text(&doc, "span", "field-hint", hint)?)?;
        add(&clocks, &c)?;
    }
    add(&body, &clocks)?;

    // Immutable walls list
    let walls = get_arr(data, "walls");
    if walls.length() > 0 {
        let wc = crate::disclosure(&doc, "How private sources stay separate")?;
        add(&wc, &el_text(&doc,"p","field-hint",
            "Exclusive sources stay excluded. Add the no-mycelium or no-swarm tag to a title before import to exclude it from automatic sharing.")?)?;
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
        &el_text(&doc, "h3", "card-title", "Edit automatic sharing")?,
    )?;
    add(&p_card, &el_text(&doc, "p", "field-hint",
        "For new imports, enable matching alone to avoid creating new releases. Review and confirm to save your changes.")?)?;
    let form = el(&doc, "div", "swarm-form-grid")?;
    let (cw, ci) = labeled_input(&doc, "New releases per hour (1–10)", "10", "number")?;
    ci.set_value(&max_hr.max(0).to_string());
    let (hw, hi) = labeled_input(
        &doc,
        "Minimum height in pixels (blank for any)",
        "720",
        "number",
    )?;
    if let Some(n) = height.as_f64().filter(|n| n.is_finite()) {
        hi.set_value(&(n as i64).to_string());
    }
    let apw = el(&doc, "label", "swarm-check")?;
    let api: web_sys::HtmlInputElement = doc.create_element("input")?.unchecked_into();
    api.set_type("checkbox");
    api.set_checked(auto_pub);
    add(&apw, &api)?;
    add(
        &apw,
        &el_text(&doc, "span", "", "Publish eligible imports automatically")?,
    )?;
    let acw = el(&doc, "label", "swarm-check")?;
    let aci: web_sys::HtmlInputElement = doc.create_element("input")?.unchecked_into();
    aci.set_type("checkbox");
    aci.set_checked(auto_cs);
    add(&acw, &aci)?;
    add(
        &acw,
        &el_text(&doc, "span", "", "Share files that match existing releases")?,
    )?;
    add(&form, &cw)?;
    add(&form, &hw)?;
    add(&form, &apw)?;
    add(&form, &acw)?;
    let qb_label = el(&doc, "label", "swarm-check")?;
    let qb: web_sys::HtmlInputElement = doc.create_element("input")?.unchecked_into();
    qb.set_type("checkbox");
    let allowed = get_arr(data, "allowed_source_backends")
        .iter()
        .any(|v| v.as_string().as_deref() == Some("qbittorrent"));
    qb.set_checked(allowed);
    add(&qb_label, &qb)?;
    add(
        &qb_label,
        &el_text(
            &doc,
            "span",
            "",
            "Include eligible private qBittorrent imports",
        )?,
    )?;
    add(&form, &qb_label)?;
    let automatic = get_bool(data, "auto_backfill_enabled");
    let label = el(&doc, "label", "swarm-check")?;
    let history_toggle: web_sys::HtmlInputElement = doc.create_element("input")?.unchecked_into();
    history_toggle.set_type("checkbox");
    history_toggle.set_checked(automatic);
    add(&label, &history_toggle)?;
    add(
        &label,
        &el_text(&doc, "span", "", "Automatically backfill my library")?,
    )?;
    add(&form, &label)?;
    add(&form,&el_text(&doc,"p","field-hint","Requires matching files and private qBittorrent imports. Checks existing imports on startup and every five minutes. Turn off automatic publishing for matches only.")?)?;
    add(&form,&el_text(&doc,"p","field-hint","qBittorrent keeps seeding to the tracker. Mycelium shares the original video using separate torrent metadata. Embedded details stay in the video. Only share files you have permission to redistribute.")?)?;
    let st_save = Rc::clone(st);
    add(
        &form,
        &btn_click(&doc, "btn sm primary", "Review sharing rules", move || {
            let Some(cap) = ci
                .value()
                .trim()
                .parse::<u32>()
                .ok()
                .filter(|v| (1..=10).contains(v))
            else {
                set_status(&st_save, "Enter a limit of 1 to 10 releases per hour.");
                let _ = ci.focus();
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
                        let _ = hi.focus();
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
            if history_toggle.checked() && !(aci.checked() && qb.checked()) {
                set_status(&st_save, "Enable matching files and private qBittorrent imports, or turn off automatic backfill.");
                return;
            }
            obj_set(
                &p,
                "auto_backfill_enabled",
                JsValue::from_bool(history_toggle.checked()),
            );
            obj_set(&p, "allow_qbittorrent", JsValue::from_bool(qb.checked()));
            request_two_phase(Rc::clone(&st_save), "/api/v1/swarm/ingest/policy", p);
        })?,
    )?;
    add(&p_card, &form)?;
    add(&body, &p_card)?;

    let history = el(&doc, "div", "card stack")?;
    add(
        &history,
        &el_text(&doc, "h3", "card-title", "Existing qBittorrent downloads")?,
    )?;
    let job = get_val(data, "backfill");
    let phase = get_str(&job, "state");
    let running =
        phase == "running" || (phase == "waiting for hourly limit" && !get_bool(&job, "automatic"));
    if !phase.is_empty() {
        let n = |key| get_num(&job, key) as u64;
        let progress = format!(
            "Backfill {phase} · {} candidates · {} matched · {} published · {} deferred · {} skipped · {} failed",
            n("total"), n("matched"), n("published"), n("deferred"), n("skipped"), n("failed")
        );
        add(&history, &el_text(&doc, "p", "", &progress)?)?;
    }
    let hint = if automatic {
        "Automatic backfill is on. Turn it off in sharing rules to stop future scans. Existing seeds stay in place."
    } else if running {
        "Stopping finishes the current file. Existing seeds stay in place."
    } else if !auto_cs || !allowed {
        "Save both sharing rules for matching files and eligible qBittorrent imports before scanning."
    } else if auto_pub {
        "Review all imported movies and TV episodes. Saved rules allow publishing new releases when no match exists."
    } else {
        "Review all imported movies and TV episodes for exact matches in Mycelium. New releases are off."
    };
    add(&history, &el_text(&doc, "p", "field-hint", hint)?)?;
    let owner = Rc::clone(st);
    if !automatic && (running || (auto_cs && allowed)) {
        add(
            &history,
            &btn_click(
                &doc,
                "btn sm",
                if running {
                    "Stop backfill"
                } else {
                    "Review library backfill"
                },
                move || {
                    let request = js_sys::Object::new();
                    obj_set(&request, "stop", JsValue::from_bool(running));
                    request_two_phase(owner.clone(), "/api/v1/swarm/ingest/backfill", request);
                },
            )?,
        )?;
    }
    if running || automatic {
        let owner = Rc::clone(st);
        add(
            &history,
            &btn_click(&doc, "btn sm", "Refresh progress", move || {
                let epoch = owner.borrow().epoch;
                load(owner.clone(), epoch);
            })?,
        )?;
    }
    add(&body, &history)?;

    // Dry-run batch preview
    let prev_card = el(&doc, "div", "card stack")?;
    add(
        &prev_card,
        &el_text(
            &doc,
            "h3",
            "card-title",
            "Estimate sharing for recent imports",
        )?,
    )?;
    add(
        &prev_card,
        &el_text(
            &doc,
            "p",
            "field-hint",
            "Check up to 50 recent movie and TV imports against saved rules. This shares nothing. The estimate uses library records and cannot verify exact matches or video height.",
        )?,
    )?;
    let out = el(&doc, "div", "stack")?;
    out.set_attribute("role", "status")?;
    let doc_c = doc.clone();
    let out_c = out.clone();
    let st_prev = Rc::clone(st);
    add(
        &prev_card,
        &btn_click(&doc, "btn sm", "Check imported files", move || {
            if out_c.has_attribute("aria-busy") {
                return;
            }
            let _ = out_c.set_attribute("aria-busy", "true");
            out_c.set_text_content(Some("Checking recent imports against saved rules…"));
            let epoch = st_prev.borrow().epoch;
            let p = js_sys::Object::new();
            obj_set(&p, "dry_run", JsValue::from_bool(true));
            let st_r = Rc::clone(&st_prev);
            let doc_r = doc_c.clone();
            let out_r = out_c.clone();
            spawn_local(async move {
                let res = api_json("POST", "/api/v1/swarm/ingest/preview", Some(&p)).await;
                if !is_live(&st_r, epoch) || !out_r.is_connected() {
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
                            out_r.set_text_content(Some(
                                "The estimate was incomplete. Check imported files again.",
                            ));
                        }
                    }
                    Err(_) => out_r.set_text_content(Some(
                        "Could not check recent imports. Check your connection and try again.",
                    )),
                }
                let _ = out_r.remove_attribute("aria-busy");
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
    if count > 50
        || get_val(value, "count").as_f64() != Some(count as f64)
        || !js_sys::Array::is_array(&get_val(value, "items"))
    {
        return Err(JsValue::NULL);
    }
    let card = el(doc, "div", "stack")?;
    let details = crate::disclosure(doc, "File decisions and reasons")?;
    let mut eligible = 0;
    for row in rows.iter() {
        let id = get_str(&row, "media_file_id");
        let reason = get_str(&row, "reason");
        if id.trim().is_empty() || reason.trim().is_empty() {
            return Err(JsValue::NULL);
        }
        let what = match get_str(&row, "disposition").as_str() {
            "publish" => {
                eligible += 1;
                "Possible new release"
            }
            "cross_seed" => {
                eligible += 1;
                "Possible match"
            }
            "skipped_disabled" => "Action disabled by saved rules",
            "blocked_rate_cap" => "Hourly publishing limit reached",
            "blocked_circuit_breaker" => "Publishing on hold",
            "blocked_exclusive_source" => "Exclusive source or unclear origin",
            "blocked_no_swarm" => "Sharing excluded",
            "blocked_unsafe_ext" => "File type excluded",
            "blocked_quality" => "Source, media or quality rule unmet",
            _ => return Err(JsValue::NULL),
        };
        let text = format!("{id} · {what} · {reason}");
        add(
            &details,
            &el_text(doc, "p", "sensitive-text brk-all", &text)?,
        )?;
    }
    let summary = if count == 0 {
        "No recent movie or TV imports to check.".into()
    } else {
        format!(
            "{count} checked · {eligible} potentially eligible · {} skipped in this check",
            count - eligible
        )
    };
    add(&card, &el_text(doc, "strong", "", &summary)?)?;
    if count > 0 {
        add(&card, &details)?;
    }
    add(out, &card)
}
