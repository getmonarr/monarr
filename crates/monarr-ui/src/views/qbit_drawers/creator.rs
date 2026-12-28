//! Review source and destination before writing a file or sharing settings with a remote client.
use super::*;

#[derive(Clone, Copy)]
struct Draft {
    app: AppState,
    remote: bool,
    client: RwSignal<String>,
    source: RwSignal<String>,
    trackers: RwSignal<String>,
    private: RwSignal<bool>,
    piece: RwSignal<String>,
    tag: RwSignal<String>,
    comment: RwSignal<String>,
    output: RwSignal<String>,
    btn: RwSignal<bool>,
    review: RwSignal<Option<Value>>,
    result: RwSignal<Option<Value>>,
    busy: RwSignal<bool>,
    error: RwSignal<String>,
}

fn invalid_path(value: &str) -> bool {
    value.chars().any(char::is_control) || value.split(['/', '\\']).any(|p| p == "..")
}

fn announce_urls(raw: &str) -> Result<Vec<String>, &'static str> {
    raw.split([',', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|url| {
            let valid = url.split_once("://").is_some_and(|(protocol, rest)| {
                matches!(
                    protocol.to_ascii_lowercase().as_str(),
                    "http" | "https" | "udp"
                ) && !rest
                    .split(['/', ':', '?', '#'])
                    .next()
                    .unwrap_or_default()
                    .is_empty()
                    && !url.chars().any(|c| c.is_whitespace() || c.is_control())
            });
            if valid {
                Ok(url.to_string())
            } else {
                Err("Enter a full HTTP, HTTPS or UDP tracker address on each line.")
            }
        })
        .collect()
}

impl Draft {
    fn new(app: AppState, remote: bool, busy: RwSignal<bool>) -> Self {
        Self {
            app,
            remote,
            busy,
            client: d::sig_str(&active_instance_id(app)),
            source: d::sig_str(""),
            trackers: d::sig_str(""),
            private: d::sig_bool(true),
            piece: d::sig_str(""),
            tag: d::sig_str(""),
            comment: d::sig_str(""),
            output: d::sig_str(""),
            btn: d::sig_bool(false),
            review: d::sig_opt_val(),
            result: d::sig_opt_val(),
            error: d::sig_str(""),
        }
    }
    fn blocked(self) -> Option<&'static str> {
        if self.remote {
            if self.client.get().is_empty() {
                return Some("Choose a connected qBittorrent client first.");
            }
            return client_write_block(self.app, &self.client.get());
        }
        if self.btn.get() && !self.private.get() {
            return Some("The BTN preset needs a private torrent. Select Private torrent or turn off the preset in advanced options.");
        }
        if !self.app.auth.get().is_admin
            || self
                .app
                .status
                .with(crate::views::settings_setup::runtime_locked)
        {
            return Some("This server is read-only. You can’t create a torrent here.");
        }
        None
    }
    fn payload(self) -> Result<Value, &'static str> {
        let source = self.source.get_untracked().trim().to_string();
        let output = self.output.get_untracked().trim().to_string();
        if source.is_empty() {
            return Err("Enter the full path to a file or folder.");
        }
        if invalid_path(&source) || invalid_path(&output) {
            return Err("Use a path without parent folder steps (../).");
        }
        if !output.is_empty() && !output.to_ascii_lowercase().ends_with(".torrent") {
            return Err("The output file name must end in .torrent.");
        }
        let trackers = announce_urls(&self.trackers.get_untracked())?;
        let piece = self.piece.get_untracked().parse::<u64>().ok();
        let mut body = json!({
            "source_path":source, "trackers":trackers, "private":self.private.get_untracked(),
            "piece_size":piece, "comment":non_empty(self.comment.get_untracked().trim().to_owned()),
            "source_tag":non_empty(self.tag.get_untracked().trim().to_owned()),
            "output_path":non_empty(output)
        });
        if self.remote {
            body["mode"] = json!("remote");
            body["instance_id"] = json!(self.client.get_untracked());
            body["start_seeding"] = json!(false);
        } else {
            body["mode"] = json!("local");
            body["btn_preflight"] = json!(self.btn.get_untracked());
            body["fail_if_exists"] = json!(true);
        }
        Ok(body)
    }
    fn submit(self) {
        if self.busy.get_untracked()
            || untrack(|| self.blocked()).is_some()
            || self.result.get_untracked().is_some()
        {
            return;
        }
        self.error.set(String::new());
        let mut body = match self.payload() {
            Ok(body) => body,
            Err(err) => {
                self.error.set(err.to_owned());
                return;
            }
        };
        let preview = self.review.get_untracked();
        let checking = preview.is_none();
        if self.remote && checking {
            self.review.set(Some(json!({})));
            return;
        }
        if !self.remote {
            body["dry_run"] = json!(checking);
            if let Some(checked) = &preview {
                body["output_path"] = checked["output_path"].clone();
                body["source_path"] = checked["source_path"].clone();
            }
        }
        self.busy.set(true);
        spawn_req_res(
            "POST",
            "/api/v1/transfers/create-torrent".into(),
            Some(body),
            Box::new(move |response| {
                let _ = self.busy.try_set(false);
                let data = match response {
                    Ok(reply) => reply,
                    Err(e) => {
                        let _ = self.error.try_set(format!(
                            "Could not {}. {e}",
                            if checking {
                                "check the destination"
                            } else if self.remote {
                                "queue the task"
                            } else {
                                "create the file"
                            }
                        ));
                        return;
                    }
                };
                if data["ok"].as_bool() != Some(true) {
                    let _=self.error.try_set(if checking {"The source did not pass the checks. Check the file name and tracker requirements."}else{"No confirmation received. Check the destination before retrying."}.to_string());
                    return;
                }
                if checking {
                    if data["dry_run"].as_bool() != Some(true)
                        || s_field(&data, &["output_path"]).is_empty()
                        || s_field(&data, &["source_path"]).is_empty()
                    {
                        let _=self.error.try_set("The server didn’t confirm both paths. Check the source and output folders.".into());
                        return;
                    }
                    let _ = self.review.try_set(Some(data));
                } else {
                    let _ = self.result.try_set(Some(data));
                    self.app.toast(
                        "ok",
                        if self.remote {
                            "Creation queued in qBittorrent"
                        } else {
                            "Torrent file created"
                        },
                    );
                }
            }),
        );
    }
}

fn private_field(label: &'static str, hint: &'static str, value: RwSignal<String>) -> AnyView {
    d::labelled_control(
        label,
        d::input_aria("text", "sensitive-text", hint, label, value, None),
    )
}

#[inline(never)]
fn fields(f: Draft) -> AnyView {
    let mut controls = vec![];
    if f.remote {
        controls.push(d::labelled_control(
            "qBittorrent client",
            d::select_ex(
                "",
                "sensitive-text",
                "qBittorrent client",
                Box::new(move || f.client.get()),
                Box::new(move |id| f.client.set(id)),
                Box::new(move || {
                    id_name_opts(
                        &f.app.qbit_instances.get(),
                        "Choose a client",
                        "instance_id",
                        "display_name",
                        true,
                    )
                }),
            ),
        ));
        controls.push(d::div_s(
            "field-hint",
            "Use paths on the selected client. Requires qBittorrent 5 or later.",
        ));
    } else {
        controls.push(d::div_s(
            "field-hint",
            "Choose a file or folder inside a media or download folder on this server.",
        ));
    }
    controls.push(private_field(
        "Source file or folder",
        "/data/media/Example",
        f.source,
    ));
    let trackers = f.trackers;
    controls.push(d::labelled_control(
        "Tracker addresses, one per line",
        view! {
            <textarea rows="2" class="sensitive-text mono" spellcheck="false"
               placeholder="https://tracker.example/announce" prop:value=move||trackers.get()
               on:input=move |ev|trackers.set(event_target_value(&ev))></textarea>
        }
        .into_any(),
    ));
    controls.push(d::div_s(
        "field-hint",
        "Tracker addresses are saved in the torrent file. They can include your private passkey.",
    ));
    controls.push(d::checkbox_row(
        "check-row",
        "Private torrent · Disable peer discovery outside trackers",
        f.private,
    ));
    controls.push(d::show_if(
        move || f.private.get() && f.trackers.with(|v| v.trim().is_empty()),
        move || {
            d::div_s(
                "field-hint",
                "A private torrent without a tracker may have no way to find peers.",
            )
        },
    ));
    let mut extra = vec![
        private_field(
            "Output file (.torrent)",
            if f.remote {
                "Use qBittorrent’s default"
            } else {
                "Use Monarr’s torrents folder"
            },
            f.output,
        ),
        d::field_select("Piece size", f.piece, PIECE_SIZE_OPTS),
        private_field("Source tag", "Optional", f.tag),
        private_field("Comment", "Optional", f.comment),
    ];
    if !f.remote {
        extra.push(d::checkbox_row(
            "check-row",
            "Check BroadcasTheNet (BTN) upload rules and use its private torrent preset",
            f.btn,
        ));
    }
    controls.push(d::details_box_open(
        "work-disclosure",
        "",
        !f.output.get_untracked().is_empty() || !f.error.get_untracked().is_empty(),
        d::strong_s("Output file and advanced options"),
        extra,
    ));
    d::el("stack g-10", controls)
}

fn review(f: Draft, checked: &Value) -> AnyView {
    let mut lines = vec![];
    if f.remote {
        let id = f.client.get_untracked();
        let name = f.app.qbit_instances.with_untracked(|rows| {
            id_name_opts(rows, "", "instance_id", "display_name", true)
                .into_iter()
                .find(|(key, _)| key == &id)
                .map(|(_, label)| label)
                .unwrap_or(id)
        });
        lines.push(("qBittorrent client", name, "kv-val sensitive-text"));
        lines.push((
            "Source",
            f.source.get_untracked(),
            "kv-val sensitive-text brk-word",
        ));
        lines.push((
            "Output",
            non_empty(f.output.get_untracked()).unwrap_or_else(|| "Client default".into()),
            "kv-val sensitive-text brk-word",
        ));
    } else {
        for (label, key) in [("Source", "source_path"), ("Output", "output_path")] {
            lines.push((
                label,
                s_field(checked, &[key]).to_string(),
                "kv-val sensitive-text brk-word",
            ));
        }
    }
    let count = announce_urls(&f.trackers.get_untracked())
        .unwrap_or_default()
        .len();
    lines.push(("Trackers", count.to_string(), "kv-val"));
    lines.push((
        "Peer discovery",
        if f.private.get_untracked() && count == 0 {
            "Private, no tracker supplied"
        } else if f.private.get_untracked() {
            "Trackers only"
        } else {
            "Public"
        }
        .to_string(),
        "kv-val",
    ));
    let mut kids = vec![
        d::strong_s(if f.remote {
            "Review before sending to qBittorrent"
        } else {
            "Check where the file will be saved"
        }),
        d::kv_grid(lines),
        d::div_s(
            "field-hint",
            if f.remote {
                "The client will receive these paths and all tracker addresses, including any passkeys. It will create the file without starting seeding."
            } else {
                "Nothing has been written. Creating this file won’t overwrite an existing torrent, upload it or start seeding."
            },
        ),
    ];
    if checked
        .pointer("/btn_preflight/ok")
        .and_then(Value::as_bool)
        == Some(true)
    {
        kids.push(d::div_s("field-hint", "BTN upload checks passed."));
    }
    d::el("subbox stack g-10", kids)
}

fn receipt(f: Draft, reply: &Value) -> AnyView {
    let mut lines = vec![];
    for (label, key) in [
        ("Saved to", "output_path"),
        ("Task ID", "task_id"),
        ("Info hash", "info_hash_v1"),
        ("Info hash v2", "info_hash_v2"),
    ] {
        let item = s_field(reply, &[key]);
        if !item.is_empty() {
            lines.push((
                label,
                item.to_owned(),
                "kv-val mono sensitive-text brk-word",
            ));
        }
    }
    for (label, key) in [
        ("Source size", "total_size"),
        ("Piece size", "piece_length"),
    ] {
        if let Some(bytes) = reply[key].as_u64() {
            lines.push((label, fmt_bytes(bytes), "kv-val"));
        }
    }
    d::el3(
        "stack g-10",
        d::div_s(
            "banner ok",
            if f.remote {
                "Queued in qBittorrent. Check the task there for progress."
            } else {
                "Torrent file created."
            },
        ),
        d::kv_grid(lines),
        d::btn("btn sm", "Done", move || {
            f.app.torrent_create_open.set(false)
        }),
    )
}

#[inline(never)]
pub fn render_create_torrent_modal(app: AppState) -> AnyView {
    d::modal_wide(
        app.torrent_create_open,
        "Create a torrent file",
        Box::new(|| {
            modal_hdr("Create .torrent","Make a small file that describes existing files. The original files stay where they are.")
        }),
        Box::new(move || {
            let mode = d::sig_str("local");
            let busy = d::sig_bool(false);
            let local = Draft::new(app, false, busy);
            let remote = Draft::new(app, true, busy);
            vec![d::fieldset_dis(
                "client-fields stack g-10",
                Box::new(move || busy.get()),
                vec![
                    d::show_if(
                        move || {
                            local.review.with(Option::is_none)
                                && remote.review.with(Option::is_none)
                        },
                        move || {
                            d::segmented(
                                vec![("local", "On this server"), ("remote", "On qBittorrent")],
                                mode,
                            )
                        },
                    ),
                    d::dyn_v(move || {
                        let f = if mode.get() == "remote" {
                            remote
                        } else {
                            local
                        };
                        if let Some(data) = f.result.get() {
                            return receipt(f, &data);
                        }
                        let preview = f.review.get();
                        let checking = preview.is_none();
                        let mut items = vec![
                            if let Some(reply) = &preview {
                                review(f, reply)
                            } else {
                                fields(f)
                            },
                            d::dyn_v(move || {
                                if let Some(msg) = f.blocked() {
                                    d::div_s("banner warn", msg)
                                } else if !f.error.get().is_empty() {
                                    d::div_t("banner warn sensitive-text brk-word", f.error.get())
                                } else {
                                    d::empty()
                                }
                            }),
                        ];
                        let mut actions = vec![];
                        if !checking {
                            actions.push(d::btn("btn sm", "Edit details", move || {
                                f.review.set(None);
                                f.error.set(String::new());
                            }));
                        }
                        actions.push(d::btn_busy_dis(
                            "btn sm primary",
                            match (f.remote, checking) {
                                (true, true) => "Review request",
                                (true, false) => "Queue in qBittorrent",
                                (false, true) => "Check destination",
                                (false, false) => "Create .torrent",
                            },
                            if checking {
                                "Checking…"
                            } else if f.remote {
                                "Sending…"
                            } else {
                                "Creating…"
                            },
                            Box::new(move || busy.get()),
                            Box::new(move || {
                                busy.get()
                                    || f.blocked().is_some()
                                    || f.source.with(|s| s.trim().is_empty())
                            }),
                            Box::new(move || f.submit()),
                        ));
                        items.push(d::el("flex wrap g-8", actions));
                        d::el("stack g-10", items)
                    }),
                ],
            )]
        }),
        Box::new(Vec::new),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn torrent_inputs_accept_real_file_names_and_keep_tracker_addresses_private_on_errors() {
        assert!(!invalid_path("/data/An..Example/file.mkv"));
        assert!(invalid_path("/data/../another/file.mkv"));
        assert!(invalid_path(r"C:\downloads\..\other"));
        assert_eq!(
            announce_urls("https://a.test/p, udp://b.test:80\nhttps://c.test")
                .unwrap()
                .len(),
            3
        );
        assert!(!announce_urls("bad://secret/123")
            .unwrap_err()
            .contains("secret"));
    }
}
