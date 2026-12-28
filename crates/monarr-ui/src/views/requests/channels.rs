//! Channel destinations are provider-specific. The saved record is redacted.
//! Never put it into an editable password field, or reuse inputs across providers.
use super::*;

const KINDS: &[(&str, &str)] = &[
    ("discord", "Discord"),
    ("slack", "Slack"),
    ("telegram", "Telegram"),
    ("gotify", "Gotify"),
    ("pushover", "Pushover"),
    ("ntfy", "ntfy"),
    ("webhook", "Webhook"),
];

const SEVERITIES: &[(&str, &str)] = &[
    ("info", "Updates, warnings and errors"),
    ("warning", "Warnings and errors"),
    ("error", "Errors only"),
    ("debug", "All messages, including debug details"),
];

/// A topic or path can grant permission to post. Only show the service host.
pub(super) fn destination_host(target: &str) -> &str {
    let Some((scheme, rest)) = target.trim().split_once("://") else {
        return "";
    };
    if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
        return "";
    }
    let authority = rest.split(['/', '?', '#', '\\']).next().unwrap_or_default();
    authority.rsplit('@').next().unwrap_or_default()
}

pub(super) fn provider(kind: &str) -> Option<&'static str> {
    KINDS
        .iter()
        .find(|(id, _)| *id == kind)
        .map(|(_, label)| *label)
}

#[derive(Clone, Copy)]
pub(super) struct Editor {
    pub open: RwSignal<bool>,
    pub saving: RwSignal<bool>,
    source: RwSignal<Value>,
    name: RwSignal<String>,
    kind: RwSignal<String>,
    destination: RwSignal<String>,
    secret: RwSignal<String>,
    enabled: RwSignal<bool>,
    severity: RwSignal<String>,
    error: RwSignal<String>,
}

impl Editor {
    pub fn new() -> Self {
        Self {
            open: d::sig_bool(false),
            saving: d::sig_bool(false),
            source: d::sig_null(),
            name: d::sig_str(""),
            kind: d::sig_str("discord"),
            destination: d::sig_str(""),
            secret: d::sig_str(""),
            severity: d::sig_str("info"),
            enabled: d::sig_bool(false),
            error: d::sig_str(""),
        }
    }

    fn reset_destination(self) {
        self.secret.set(String::new());
        self.destination.set(String::new());
        self.error.set(String::new());
    }

    pub fn edit(self, row: &Value) {
        if self.saving.get_untracked() {
            return;
        }
        self.reset_destination();
        self.name.set(s_field(row, &["name"]).to_owned());
        let kind = s_field(row, &["kind", "channel_type", "provider"]);
        self.kind
            .set(if kind.is_empty() { "discord" } else { kind }.to_owned());
        self.enabled.set(b_field(row, &["enabled"]));
        let severity = s_field(row, &["min_severity"]);
        self.severity.set(
            if severity.is_empty() {
                "info"
            } else {
                severity
            }
            .to_owned(),
        );
        self.source.set(row.clone());
        self.open.set(true);
    }

    fn payload(self) -> Result<Value, String> {
        let name = self.name.get_untracked();
        let name = name.trim();
        if name.is_empty() {
            return Err("Name the channel so you can recognize it later.".into());
        }
        let kind = self.kind.get_untracked();
        let destination = self.destination.get_untracked();
        let dest = destination.trim();
        let secret = self.secret.get_untracked();
        let secret = secret.trim();
        let row = self.source.get_untracked();
        let editing = !s_field(&row, &["id"]).is_empty();
        let previous = s_field(&row, &["target", "webhook_url", "url"]);
        let key = s_field(&row, &["vault_secret_key"]);
        // A sealed topic URL by itself does not mean ntfy has an access token.
        let has_secret = editing && !key.is_empty() && !key.ends_with(".target");
        let mut cfg = row
            .get("config_json")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({}));
        let target = match kind.as_str() {
            "telegram" => {
                if !dest.is_empty() {
                    if dest.parse::<i64>().is_err()
                        && !dest.strip_prefix('@').is_some_and(|name| {
                            !name.is_empty()
                                && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                        })
                    {
                        return Err(
                            "Use a numeric chat ID or a channel name like @my_channel.".into()
                        );
                    }
                    cfg["chat_id"] = json!(dest);
                }
                if cfg.get("chat_id").is_none_or(|id| {
                    id.as_i64().is_none() && id.as_str().is_none_or(|v| v.trim().is_empty())
                }) {
                    return Err("Enter a Telegram chat ID or channel name starting with @.".into());
                }
                if secret.is_empty() && !has_secret && previous.is_empty() {
                    return Err("Enter the bot token for this Telegram chat.".into());
                }
                previous
            }
            "pushover" => {
                if !dest.is_empty() {
                    cfg["user"] = json!(dest);
                }
                if s_field(&cfg, &["user"]).is_empty() && previous.is_empty() {
                    return Err("Enter your Pushover user key.".into());
                }
                if secret.is_empty() && !has_secret && previous.is_empty() {
                    return Err("Enter the Pushover application token.".into());
                }
                previous
            }
            _ => {
                if dest.is_empty() && previous.is_empty() {
                    return Err("Enter the destination URL.".into());
                }
                if !dest.is_empty() {
                    crate::views::ops::parse_req_http_url(dest, "Destination")?;
                    if dest.contains("REDACTED") || dest.contains(char::is_whitespace) {
                        return Err("Paste the full URL without spaces or masked values.".into());
                    }
                    if matches!(kind.as_str(), "gotify" | "ntfy")
                        && editing
                        && has_secret
                        && !previous.is_empty()
                        && previous != dest
                        && secret.is_empty()
                    {
                        return Err("Re-enter the access token for the new server.".into());
                    }
                }
                if kind == "gotify" && secret.is_empty() && !has_secret {
                    return Err("Enter the Gotify application token.".into());
                }
                if dest.is_empty() {
                    previous
                } else {
                    dest
                }
            }
        };
        let mut body = json!({
            "name": name,
            "kind": kind,
            "target": target,
            "enabled": self.enabled.get_untracked(),
            "min_severity": self.severity.get_untracked(),
            "config_json": cfg,
        });
        // Preserve settings managed through the other API clients on edits.
        for key in [
            "id",
            "events",
            "include_tags",
            "rate_limit_rpm",
            "redacted_payload_mode",
        ] {
            if let Some(value) = row.get(key) {
                body[key] = value.clone();
            }
        }
        insert_nonempty_str(&mut body, "secret", secret);
        Ok(body)
    }

    fn submit(self, app: AppState, tick: RwSignal<u64>) {
        if self.saving.get_untracked() {
            return;
        }
        let body = match self.payload() {
            Ok(v) => v,
            Err(e) => {
                self.error.set(e);
                return;
            }
        };
        let id = s_field(&body, &["id"]);
        let (method, path) = if id.is_empty() {
            ("POST", "/api/v1/notifications/channels".to_string())
        } else {
            (
                "PATCH",
                crate::api::fmt_pre("/api/v1/notifications/channels/", &url_encode(id)),
            )
        };
        let enabled = self.enabled.get_untracked();
        self.error.set(String::new());
        self.saving.set(true);
        run_api(
            method,
            path,
            body,
            Box::new(move |_| {
                let _ = self.open.try_set(false);
                let _ = tick.try_update(|n| *n += 1);
                app.toast(
                    "ok",
                    if enabled {
                        "Channel saved and enabled."
                    } else {
                        "Channel saved. You can send a test while it’s paused."
                    },
                );
            }),
            Box::new(move |err| {
                if self.open.try_get_untracked() == Some(true) {
                    self.error.set(err);
                } else {
                    app.toast("danger", "Couldn’t save the notification channel.");
                }
            }),
            Some(Box::new(move || {
                let _ = self.saving.try_set(false);
            })),
        );
    }

    fn connection_fields(self) -> AnyView {
        let kind = self.kind.get();
        let editing = self.source.with(|row| !s_field(row, &["id"]).is_empty());
        let (target_label, placeholder, hint, token_label) = match kind.as_str() {
            "telegram" => ("Chat ID or @channel", "-1001234567890", "The bot must be able to post in this chat.", "Bot token"),
            "pushover" => ("User key", "Your Pushover user key", "Use the user key for the recipient and the token for your application.", "Application token"),
            "gotify" => ("Gotify server URL", "https://gotify.example.org", "Monarr adds the /message path for you.", "Application token"),
            "ntfy" => ("Topic URL", "https://ntfy.sh/my-topic", "Include the topic at the end of the address.", "Access token (optional)"),
            "discord" => ("Discord webhook URL", "https://discord.com/api/webhooks/…", "Copy the webhook URL for the Discord channel that should receive updates.", ""),
            "slack" => ("Slack webhook URL", "https://hooks.slack.com/services/…", "Use the incoming webhook URL for your Slack channel.", ""),
            _ => ("Webhook URL", "https://example.org/alerts", "Monarr sends events as JSON. A signing secret lets the receiver verify the message.", "Signing secret (optional)"),
        };
        let target = if kind == "telegram" || kind == "gotify" {
            d::field_input(target_label, placeholder, self.destination)
        } else {
            private_field(target_label, placeholder, self.destination)
        };
        let mut fields = vec![target, d::div_s("field-hint", hint)];
        if !token_label.is_empty() {
            fields.push(private_field(
                token_label,
                "Paste the value here",
                self.secret,
            ));
        } else {
            fields.push(d::details_box(
                "debug-raw",
                "",
                d::text("Optional signing secret"),
                vec![private_field(
                    "Signing secret",
                    "Only for signed deliveries",
                    self.secret,
                )],
            ));
        }
        if editing {
            fields.push(d::div_s(
                "field-hint",
                "Leave connection fields blank to keep the saved values.",
            ));
        }
        d::el("stack g-8", fields)
    }

    pub fn modal(self, app: AppState, tick: RwSignal<u64>) -> AnyView {
        Effect::new(move |_| {
            let _ = app.escape_tick.get();
            self.open.set(false);
        });
        Effect::new(move |_| {
            if !self.open.get() {
                self.reset_destination();
                self.source.set(Value::Null);
            }
        });
        d::modal_wide(
            self.open,
            "Notification channel",
            Box::new(move || {
                let editing = self
                    .source
                    .with_untracked(|v| !s_field(v, &["id"]).is_empty());
                vec![d::h3_t(
                    "",
                    if editing {
                        "Edit notification channel"
                    } else {
                        "Add notification channel"
                    }
                    .into(),
                )]
            }),
            Box::new(move || {
                let editing = self
                    .source
                    .with_untracked(|v| !s_field(v, &["id"]).is_empty());
                let picker = if editing {
                    d::div_s(
                        "field-label",
                        provider(&self.kind.get_untracked()).unwrap_or("Channel"),
                    )
                } else {
                    d::labelled_control(
                        "Service",
                        d::select_ex(
                            "",
                            "",
                            "Service",
                            Box::new(move || self.kind.get()),
                            Box::new(move |kind| {
                                if kind != self.kind.get_untracked() {
                                    self.reset_destination();
                                    self.kind.set(kind);
                                }
                            }),
                            Box::new(|| KINDS.iter().map(|&(v, n)| (v.into(), n.into())).collect()),
                        ),
                    )
                };
                let fields = d::fieldset_dis(
                    "channel-fields stack",
                    Box::new(move || self.saving.get()),
                    vec![
                        d::el2(
                            "two-col",
                            picker,
                            d::field_input("Channel name", "Living room alerts", self.name),
                        ),
                        d::dyn_v(move || self.connection_fields()),
                        d::field_select("Send me", self.severity, SEVERITIES),
                        d::checkbox_row(
                            "check-row",
                            "Send event notifications to this channel",
                            self.enabled,
                        ),
                        d::show_if(
                            move || !self.enabled.get(),
                            || {
                                d::div_s("field-hint","Paused. You can send a test before turning on event notifications.")
                            },
                        ),
                    ],
                );
                vec![view! {
                <div class="channel-entry" on:input=move |_| self.error.set(String::new())>{fields}</div>
            }.into_any(), d::show_if(move || !self.error.get().is_empty(), move ||
                d::el_role("banner warn","alert",String::new(),false,vec![d::text_s(self.error.get())]))]
            }),
            Box::new(move || {
                vec![
                    d::btn("btn", "Cancel", move || self.open.set(false)),
                    d::btn_dyn(
                        || "btn primary",
                        move || self.saving.get(),
                        move || {
                            if self.saving.get() {
                                "Saving…"
                            } else if self.enabled.get() {
                                "Save and enable"
                            } else {
                                "Save paused"
                            }
                            .into()
                        },
                        move || self.submit(app, tick),
                    ),
                ]
            }),
        )
    }
}

fn private_field(
    label: &'static str,
    placeholder: &'static str,
    value: RwSignal<String>,
) -> AnyView {
    d::labelled_control(label, view! {
        <input type="password" autocomplete="new-password" placeholder=placeholder spellcheck="false"
            prop:value=move || value.get() on:input=move |ev| value.set(event_target_value(&ev))/>
    }.into_any())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn telegram_and_pushover_use_distinct_destinations_without_a_webhook() {
        Owner::new().with(|| {
            let c = Editor::new();
            c.name.set("Test".into());
            c.kind.set("telegram".into());
            c.secret.set("example".into());
            assert!(c.payload().is_err());
            c.destination.set("-1234".into());
            let telegram = c.payload().unwrap();
            assert_eq!(
                telegram
                    .pointer("/config_json/chat_id")
                    .and_then(Value::as_str),
                Some("-1234")
            );
            assert!(!b_field(&telegram, &["enabled"]));
            assert_eq!(s_field(&telegram, &["secret"]), "example");
            assert_eq!(s_field(&telegram, &["target"]), "");
            c.kind.set("pushover".into());
            c.destination.set("recipient".into());
            let pushover = c.payload().unwrap();
            assert_eq!(
                pushover
                    .pointer("/config_json/user")
                    .and_then(Value::as_str),
                Some("recipient")
            );
            assert!(pushover.pointer("/config_json/chat_id").is_none());
        });
    }

    #[test]
    fn editing_a_topic_only_channel_does_not_require_a_token_or_show_the_topic() {
        Owner::new().with(|| {
            let c=Editor::new();
            let row=json!({"name":"Alerts","kind":"ntfy","id":"n","vault_secret_key":"notif.n.target","target":"https://example.org/old"});
            c.edit(&row);
            c.destination.set("https://example.org/new".into());
            let change=c.payload().unwrap();
            assert_eq!(s_field(&change, &["target"]), "https://example.org/new");
            assert_eq!(destination_host("https://a:b@example.org:8000/hidden?key=value"),"example.org:8000");
            assert_eq!(destination_host("secret"),"");
            let mut secured=row;
            secured["vault_secret_key"]=json!("notif.n.secret");
            c.edit(&secured);
            c.destination.set("https://different.example.org/new".into());
            assert!(c.payload().is_err());
        });
    }

    #[test]
    fn editing_a_paused_channel_keeps_the_vault_reference_and_event_filter() {
        Owner::new().with(|| {
            let c = Editor::new();
            let row = json!({"name":"Test","kind":"pushover","enabled":false,"id":"c1",
                "events":["import"],"vault_secret_key":"notif.c1.secret","target":"",
                "config_json":{"user":"[REDACTED]","sound":"none"}});
            c.edit(&row);
            c.enabled.set(true);
            let edited = c.payload().unwrap();
            assert_eq!(edited.get("events"), row.get("events"));
            assert_eq!(edited.get("config_json"), row.get("config_json"));
            assert!(edited.get("secret").is_none());
            assert!(b_field(&edited, &["enabled"]));
        });
    }
}
