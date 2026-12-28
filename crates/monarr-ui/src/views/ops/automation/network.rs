//! Network setup stays local to the announcements page. Credentials only travel on save.
use super::IrcState;
use crate::api::{arr_field, b_field, i_field, s_field, spawn_req_res};
use crate::components::dom as d;
use crate::json_lite::{json, Value};
use leptos::prelude::*;

pub(super) fn editable(row: &Value) -> bool {
    s_field(row, &["source"]) == "ui"
        && !s_field(row, &["id"]).is_empty()
        && b_field(row, &["use_tls"])
        && s_field(row, &["invite_bot"]).is_empty()
        && arr_field(row, &["channels"])
            .iter()
            .all(|v| v.as_str().is_some_and(|v| !v.contains(char::is_whitespace)))
}

fn joined(row: &Value, key: &str) -> String {
    arr_field(row, &[key])
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

fn tokens(input: &str) -> Vec<&str> {
    input
        .split(',')
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .collect()
}

fn validate_fields(
    name: &str,
    server: &str,
    port: &str,
    nick: &str,
    channels: &str,
    bots: &str,
) -> Result<u16, &'static str> {
    if name.trim().is_empty() {
        return Err("Give this network a name you’ll recognize.");
    }
    let invalid = |s: &str| s.contains(|c: char| c.is_control() || c.is_whitespace() || c == ',');
    let host = server.trim();
    if host.is_empty()
        || invalid(host)
        || host.contains(['/', '@', '?', '#'])
        || (host.contains(':')
            && host
                .trim_matches(['[', ']'])
                .parse::<std::net::Ipv6Addr>()
                .is_err())
    {
        return Err(
            "Enter a public IRC host such as irc.example.org. Put the port in its own field.",
        );
    }
    let port = port
        .trim()
        .parse::<u16>()
        .ok()
        .filter(|v| *v > 0)
        .ok_or("Use a TLS port from 1 to 65535.")?;
    if nick.trim().is_empty() || invalid(nick.trim()) {
        return Err("Enter your IRC nickname without spaces or commas.");
    }
    let channels = tokens(channels);
    if channels.is_empty()
        || channels
            .iter()
            .any(|c| !c.starts_with('#') || c.len() < 2 || invalid(c))
    {
        return Err("Enter a channel like #announce. Separate channels with commas and leave out passwords.");
    }
    if channels
        .iter()
        .any(|c| c.eq_ignore_ascii_case("#BTN-Support"))
    {
        return Err("Choose an announcement channel. BTN does not allow automatic access to its support channel.");
    }
    if tokens(bots).iter().any(|s| invalid(s)) {
        return Err("Separate bot nicknames with commas.");
    }
    Ok(port)
}

pub(super) fn editor(s: IrcState, edit: RwSignal<Option<Value>>) -> AnyView {
    d::dyn_v(move || {
        let Some(row) = edit.get() else {
            return d::empty();
        };
        let app = s.app;
        let exists = row.is_object();
        let saved_auth = !s_field(&row, &["vault_secret_key"]).is_empty();
        let name = d::sig_str(s_field(&row, &["name"]));
        let host = d::sig_str(s_field(&row, &["server"]));
        let port = if exists {
            d::sig_str(&i_field(&row, &["port"]).to_string())
        } else {
            d::sig_str("6697")
        };
        let nick = d::sig_str(s_field(&row, &["nick"]));
        let channels = d::sig_str(&joined(&row, "channels"));
        let bots = d::sig_str(&joined(&row, "announce_bots"));
        let auth = d::sig_str(if exists {
            s_field(&row, &["auth_method"])
        } else {
            "none"
        });
        let password = d::sig_str("");
        let enabled = d::sig_bool(b_field(&row, &["enabled"]));
        let kind = d::sig_str(if exists {
            s_field(&row, &["definition_id"])
        } else {
            "generic"
        });
        let indexer = d::sig_str(s_field(&row, &["indexer_id"]));
        let original = StoredValue::new(row);
        let busy = d::sig_bool(false);
        let error = d::sig_str("");
        let definitions = d::sig_vals();
        let preset = if exists {
            d::empty()
        } else {
            spawn_req_res(
                "GET",
                "/api/v1/racer/definitions".into(),
                None,
                Box::new(move |res| {
                    if let Ok(data) = res {
                        let _ = definitions.try_set(arr_field(&data, &["definitions"]).to_vec());
                    }
                }),
            );
            d::show_if(
                move || !definitions.with(Vec::is_empty),
                move || {
                    d::labelled_control(
                        "Network preset",
                        d::select_ex(
                            "",
                            "",
                            "Network preset",
                            Box::new(move || kind.get()),
                            Box::new(move |id| {
                                // Preserve custom values when switching between templates.
                                let prev = kind.get_untracked();
                                let defs = definitions.get_untracked();
                                let lookup =
                                    |key: &str| defs.iter().find(|v| s_field(v, &["id"]) == key);
                                let empty = Value::Null;
                                let old = lookup(&prev).unwrap_or(&empty);
                                let next = lookup(&id).unwrap_or(&empty);
                                let defaults = |v: &Value| {
                                    [
                                        (
                                            name,
                                            if s_field(v, &["id"]) == "generic" {
                                                String::new()
                                            } else {
                                                s_field(v, &["name"]).to_string()
                                            },
                                        ),
                                        (host, s_field(v, &["default_server"]).to_string()),
                                        (
                                            port,
                                            match i_field(v, &["default_port"]) {
                                                0 => "6697".to_string(),
                                                n => n.to_string(),
                                            },
                                        ),
                                        (channels, joined(v, "default_channels")),
                                        (bots, joined(v, "announce_bots")),
                                    ]
                                };
                                for ((sig, before), (_, after)) in
                                    defaults(old).into_iter().zip(defaults(next))
                                {
                                    if sig.with_untracked(|v| v.is_empty() || *v == before) {
                                        sig.set(after);
                                    }
                                }
                                kind.set(id);
                            }),
                            Box::new(move || {
                                let mut opts = vec![("generic".into(), "Custom network".into())];
                                opts.extend(definitions.with(|rows| {
                                    rows.iter()
                                        .filter(|d| s_field(d, &["id"]) != "generic")
                                        .map(|d| {
                                            (
                                                s_field(d, &["id"]).to_string(),
                                                s_field(d, &["name"]).to_string(),
                                            )
                                        })
                                        .collect::<Vec<_>>()
                                }));
                                opts
                            }),
                        ),
                    )
                },
            )
        };
        let mode = move || {
            s.racer_st
                .with(|v| v.get("listen_only").and_then(Value::as_bool))
        };
        let save = move || {
            if busy.get_untracked() {
                return;
            }
            let mut body = original.get_value();
            let edited_id = s_field(&body, &["id"]);
            let n = name.get_untracked();
            let h = host.get_untracked();
            let nn = nick.get_untracked();
            let cc = channels.get_untracked();
            let bb = bots.get_untracked();
            let port = match validate_fields(&n, &h, &port.get_untracked(), &nn, &cc, &bb) {
                Ok(port) => port,
                Err(msg) => {
                    error.set(msg.into());
                    return;
                }
            };
            if exists && !s.racer_networks.with_untracked(|rows| rows.contains(&body)) {
                error.set(
                    "This network changed. Cancel and reopen it to review the latest settings."
                        .into(),
                );
                return;
            }
            if s.racer_networks.with_untracked(|rows| {
                rows.iter().any(|r| {
                    s_field(r, &["id"]) != edited_id
                        && s_field(r, &["name"]).eq_ignore_ascii_case(n.trim())
                })
            }) {
                error.set("Another network uses this name. Choose a different name.".into());
                return;
            }
            if enabled.get_untracked() && untrack(mode).is_none() {
                error.set("Check the IRC download mode before connecting. You can still save this network paused.".into());
                return;
            }
            if !exists {
                body = json!({ "source":"ui","use_tls":true });
            }
            body["name"] = json!(n.trim());
            body["server"] = json!(h.trim());
            body["port"] = json!(port);
            body["nick"] = json!(nn.trim());
            body["channels"] = json!(tokens(&cc));
            body["announce_bots"] = json!(tokens(&bb));
            body["definition_id"] = json!(kind.get_untracked());
            let source = indexer.get_untracked();
            body["indexer_id"] = if source.trim().is_empty() {
                Value::Null
            } else {
                json!(source.trim())
            };
            let auth = auth.get_untracked();
            body["auth_method"] = json!(auth.clone());
            if auth != "none" && !saved_auth {
                let secret = password.get_untracked();
                if secret.trim().is_empty() {
                    error.set("Enter the IRC password or choose no sign-in.".into());
                    return;
                }
                body["password"] = json!(secret);
            }
            let connect = enabled.get_untracked();
            body["enabled"] = json!(connect);
            busy.set(true);
            error.set(String::new());
            spawn_req_res(
                "POST",
                "/api/v1/racer/networks".into(),
                Some(body),
                Box::new(move |res| {
                    let _ = busy.try_set(false);
                    if res.is_ok() {
                        let _ = password.try_set(String::new());
                        let _ = edit.try_set(None);
                        app.toast(
                            "ok",
                            if connect {
                                "Network saved. Check the connection below."
                            } else {
                                "Network saved and paused. Choose Edit network to connect."
                            },
                        );
                    } else {
                        let _=error.try_set("Couldn’t save the network. Check the public host, channel names and vault access. Your entries are still here.".into());
                    }
                    app.trigger_refresh();
                }),
            );
        };
        d::fieldset_dis("card stack g-12",Box::new(move ||busy.get()),vec![
            d::h3_s("card-title",if exists {"Edit IRC network"}else{"Add IRC network"}),
            d::div_s("field-hint","Use the connection details supplied by your tracker. Monarr connects over TLS."),
            d::el2("auto-form-pair",preset,d::field_input("Network name","My tracker",name)),
            d::fieldset_dis("auto-form-pair auto-endpoint",Box::new(move ||saved_auth),vec![
                d::field_input("Server host","irc.example.org",host),
                d::field_input_ty("TLS port","number","6697",port)]),
            d::el2("auto-form-pair",d::field_input("IRC nickname","Your registered nickname",nick),
                d::field_input("Announcement channels, separated by commas","#announce",channels)),
            if saved_auth {
                d::div_s("field-hint","Uses the saved password. To connect to a different server, add a separate network.")
            } else {
                d::el2("auto-form-pair",d::field_select("IRC sign-in",auth,&[
                    ("none","No sign-in"),("nickserv","NickServ"),("sasl_plain","SASL PLAIN"),("server_pass","Server password")]),
                    d::show_if(move ||auth.get()!="none",move ||d::field_input_ty("IRC password","password","Stored in the vault",password)))
            },
            d::details_box("auto-disclosure","",d::strong_s("Bot names and search source"),vec![
                d::el2("auto-form-pair",d::field_input("Announcement bots, separated by commas","Use network defaults",bots),
                    d::field_input("Search source ID","Optional",indexer))]),
            d::checkbox_row("check-row","Connect when saved",enabled),
            d::dyn_v(move || {
                let m=mode();
                if !enabled.get() {d::div_s("field-hint","This network will stay paused until you connect it from Edit network.")}
                else if m==Some(true) {d::div_s("field-hint","Listen only is on. Announcements won’t start downloads.")}
                else if m==Some(false) {d::div_s("ops-callout warn","Automatic downloads are on. Matching releases can start downloading as soon as you connect.")}
                else {d::div_s("ops-callout warn","Download mode unavailable. Save paused or wait for IRC status to refresh.")}
            }),
            d::dyn_v(move ||if error.get().is_empty(){d::empty()}else{d::el_role("ops-callout danger","alert",String::new(),false,vec![d::div_t("",error.get())])}),
            d::el2("flex wrap g-8",
                d::btn_dyn(||"btn primary",move ||busy.get() || (enabled.get() && mode().is_none()),
                    move ||if busy.get(){"Saving…"}else if enabled.get(){"Save and connect"}else{"Save paused"}.into(),save),
                d::btn("btn","Cancel",move || edit.set(None))),
        ])
    })
}
