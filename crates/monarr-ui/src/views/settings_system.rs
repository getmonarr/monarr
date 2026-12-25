use crate::api::{
    api_get, api_patch, api_post, arr_field, b_field, copy_to_clipboard, f_field, fmt_fixed1,
    i_field, s_field, short_iso_time, url_encode, window,
};
use crate::components::dom::{self as d, IconKind};
use crate::json_lite::{json, Value};
use crate::state::AppState;
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

#[derive(Clone, Copy)]
struct CfgForm {
    lock_mutations: RwSignal<bool>,
    guardian_dry_run: RwSignal<bool>,
    disable_qbt_limits: RwSignal<bool>,
    torznab_proxy: RwSignal<bool>,
    tv_gateway_url: RwSignal<String>,
    import_mode: RwSignal<String>,
    sidecar_read: RwSignal<bool>,
    sidecar_write: RwSignal<bool>,
    dirty: RwSignal<bool>,
}

impl CfgForm {
    fn new() -> Self {
        Self {
            lock_mutations: d::sig_bool(false),
            guardian_dry_run: d::sig_bool(true),
            disable_qbt_limits: d::sig_bool(false),
            torznab_proxy: d::sig_bool(false),
            tv_gateway_url: d::sig_str(""),
            import_mode: d::sig_str("hardlink_or_copy"),
            sidecar_read: d::sig_bool(true),
            sidecar_write: d::sig_bool(false),
            dirty: d::sig_bool(false),
        }
    }

    fn hydrate(&self, cfg: &Value) {
        if cfg.is_null() {
            return;
        }
        let general = cfg.get("general").unwrap_or(&Value::Null);
        let guard = cfg.get("guardian").unwrap_or(&Value::Null);
        let web = cfg.get("web").unwrap_or(&Value::Null);
        let storage = cfg.get("storage").unwrap_or(&Value::Null);
        let media = cfg.get("media").unwrap_or(&Value::Null);

        self.lock_mutations
            .set(b_field(general, &["lock_runtime_mutations"]));
        self.guardian_dry_run.set(b_field(guard, &["dry_run"]));
        self.disable_qbt_limits
            .set(b_field(guard, &["disable_qbt_default_share_limits"]));
        self.torznab_proxy
            .set(b_field(web, &["enable_torznab_proxy"]));
        self.tv_gateway_url
            .set(s_field(web, &["tv_gateway_url"]).to_string());
        let im = s_field(storage, &["import_mode"]);
        self.import_mode.set(if im.is_empty() {
            "hardlink_or_copy".to_string()
        } else {
            im.to_string()
        });
        self.sidecar_read
            .set(b_field(media, &["artwork_sidecar_read"]));
        self.sidecar_write
            .set(b_field(media, &["artwork_sidecar_write"]));
        self.dirty.set(false);
    }

    fn patch(&self) -> Result<Value, String> {
        let tv_url = validate_optional_url("TV Gateway URL", &self.tv_gateway_url.get_untracked())?;
        Ok(json!({
            "general": {
                "lock_runtime_mutations": self.lock_mutations.get_untracked(),
            },
            "guardian": {
                "dry_run": self.guardian_dry_run.get_untracked(),
                "disable_qbt_default_share_limits": self.disable_qbt_limits.get_untracked(),
            },
            "web": {
                "enable_torznab_proxy": self.torznab_proxy.get_untracked(),
                "tv_gateway_url": tv_url,
            },
            "storage": {
                "import_mode": self.import_mode.get_untracked(),
            },
            "media": {
                "artwork_sidecar_read": self.sidecar_read.get_untracked(),
                "artwork_sidecar_write": self.sidecar_write.get_untracked(),
            }
        }))
    }

    /// The server already holds every value here, as after a confirmed save.
    fn saved(&self, cfg: &Value) -> bool {
        let Ok(patch) = self.patch() else {
            return false;
        };
        let null = Value::Null;
        patch.as_object().is_some_and(|sections| {
            sections.iter().all(|(section, keys)| {
                let live = cfg.get(section.as_str()).unwrap_or(&null);
                keys.as_object().is_some_and(|keys| {
                    keys.iter()
                        .all(|(key, v)| live.get(key.as_str()).unwrap_or(&null) == v)
                })
            })
        })
    }
}

#[derive(Debug, PartialEq, Eq)]
struct GuardrailPrompt {
    title: &'static str,
    blast_summary: String,
    confirm_label: &'static str,
    ack_label: &'static str,
}

fn config_guardrail_confirm(
    cur: &Value,
    next_lock: bool,
    next_dry: bool,
    next_disable_limits: bool,
) -> Option<GuardrailPrompt> {
    let prev_lock = cur
        .pointer("/general/lock_runtime_mutations")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let prev_dry = cur
        .pointer("/guardian/dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let prev_disable_limits = cur
        .pointer("/guardian/disable_qbt_default_share_limits")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let enabling_lock = !prev_lock && next_lock;
    let weakening_dry = prev_dry && !next_dry;
    let weakening_limits = !prev_disable_limits && next_disable_limits;
    if !enabling_lock && !weakening_dry && !weakening_limits {
        return None;
    }

    let mut impacts = Vec::new();
    if enabling_lock {
        impacts.push(
            "Locking runtime mutations permanently disables config, vault, and module writes from the UI and API until you stop Monarr, run `monarr unlock-mutations`, and edit monarr.toml.",
        );
    }
    if weakening_dry {
        impacts.push(
            "Guardian dry-run will turn OFF, enabling live automated torrent pruning/actions.",
        );
    }
    if weakening_limits {
        impacts.push("Default qBittorrent share limits will be disabled.");
    }

    let (title, confirm_label, ack_label) = if enabling_lock && !(weakening_dry || weakening_limits)
    {
        (
            "Lock runtime mutations?",
            "Lock Runtime Mutations",
            "I understand unlocking requires CLI `monarr unlock-mutations`, editing monarr.toml, and restarting Monarr.",
        )
    } else if enabling_lock {
        (
            "Lock runtime mutations & weaken safety guardrails?",
            "Apply Lock & Guardrail Changes",
            "I understand unlocking requires CLI `monarr unlock-mutations` + monarr.toml edit, and live Guardian changes will apply.",
        )
    } else {
        (
            "Weaken Guardian safety guardrails?",
            "Apply Live Guardrail Change",
            "I understand this enables live enforcement or removes default share limits.",
        )
    };

    Some(GuardrailPrompt {
        title,
        blast_summary: impacts.join(" "),
        confirm_label,
        ack_label,
    })
}

fn fmt_uptime(secs: i64) -> String {
    if secs <= 0 {
        return "0d 0h 0m".to_string();
    }
    let d = secs / 86_400;
    let h = (secs % 86_400) / 3600;
    let m = (secs % 3600) / 60;
    crate::api::sbuf!(d, "d ", h, "h ", m, "m")
}

fn validate_optional_url(label: &str, raw: &str) -> Result<Value, String> {
    let t = raw.trim();
    if t.is_empty() {
        return Ok(Value::Null);
    }
    let lower = t.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("http://")
        .or_else(|| lower.strip_prefix("https://"))
        .ok_or_else(|| crate::api::fmt_suf(&(label), " must start with http:// or https://"))?;
    let host = rest.split(['/', '?', '#']).next().unwrap_or("").trim();
    if host.is_empty() {
        return Err(crate::api::fmt_suf(
            &(label),
            " must include a hostname or IP",
        ));
    }
    Ok(json!(t))
}

fn mcp_url_for(cfg: &Value) -> String {
    let origin = window()
        .location()
        .origin()
        .unwrap_or_else(|_| "http://127.0.0.1:8787".to_string());
    let raw_path = cfg
        .pointer("/mcp/http_path")
        .and_then(Value::as_str)
        .unwrap_or("");
    let http_path = if raw_path.is_empty() {
        "/mcp"
    } else {
        raw_path
    };
    crate::api::sbuf!(origin, http_path)
}

fn mcp_snippet(tab: &str, mcp_url: &str) -> String {
    match tab {
        "json" => crate::json_lite::to_string_pretty(&json!({
            "mcpServers": {
                "monarr": {
                    "url": mcp_url,
                    "headers": {
                        "Authorization": "Bearer <YOUR_MCP_TOKEN>"
                    }
                }
            }
        }))
        .unwrap_or_default(),
        "curl" => crate::api::fmt_wrap("curl -sS -X POST \"", &(mcp_url), "\" \\\n  -H \"Content-Type: application/json\" \\\n  -H \"Authorization: Bearer <YOUR_MCP_TOKEN>\" \\\n  -d '{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}'"),
        _ => mcp_url.to_string(),
    }
}

fn outcome_tone(outcome: &str) -> &'static str {
    let lc = outcome.to_ascii_lowercase();
    if lc.contains("ok") || lc.contains("success") || lc.contains("allow") || lc.contains("exec") {
        "ok"
    } else if lc.contains("err") || lc.contains("fail") || lc.contains("reject") {
        "danger"
    } else if lc.contains("dry")
        || lc.contains("deny")
        || lc.contains("block")
        || lc.contains("warn")
    {
        "warn"
    } else {
        "info"
    }
}

fn cfg_checkbox(label: &'static str, sig: RwSignal<bool>, dirty: RwSignal<bool>) -> AnyView {
    d::check_ex(
        label,
        Box::new(move || sig.get()),
        Box::new(|| false),
        Box::new(move |v| {
            sig.set(v);
            dirty.set(true);
        }),
    )
}

fn cfg_url_field(
    id: &'static str,
    label: &'static str,
    ph: &'static str,
    sig: RwSignal<String>,
    dirty: RwSignal<bool>,
) -> AnyView {
    d::el(
        "field",
        vec![
            d::label_for(id, label.to_string()),
            d::input_ex(d::InputCfg {
                id,
                cls: "input-sm",
                min: "",
                step: "",
                ty: Box::new(|| "url"),
                placeholder: Box::new(move || ph.to_string()),
                value: Box::new(move || sig.get()),
                on_input: Box::new(move |v| {
                    sig.set(v);
                    dirty.set(true);
                }),
                on_enter: None,
            }),
        ],
    )
}

fn render_health_kpis(tel: &Value, readiness: &Value) -> AnyView {
    let loaded = !tel.is_null();
    let uptime = if loaded {
        fmt_uptime(i_field(tel, &["uptime_secs"]))
    } else {
        "—".to_string()
    };
    let started = short_iso_time(s_field(tel, &["started_utc"]));
    let uptime_detail = if started.is_empty() {
        "Daemon uptime".to_string()
    } else {
        crate::api::fmt_pre("Since ", &(started))
    };

    let sample = readiness
        .pointer("/memory/rss_bytes")
        .and_then(Value::as_u64);
    let rss_opt = sample.or_else(|| tel.get("process_rss_bytes").and_then(Value::as_u64));
    let rss_val = match rss_opt {
        Some(b) => super::readiness::resident(b),
        None if loaded => "Unavailable".into(),
        None => "—".into(),
    };
    let rss_detail = if sample.is_some() {
        "Latest readiness reading"
    } else {
        "Process resident memory"
    }
    .to_string();

    let http = tel.get("http").unwrap_or(&Value::Null);
    let total_req = i_field(http, &["total_requests"]);
    let in_flight = i_field(http, &["in_flight"]);
    let s4xx = i_field(http, &["status_4xx"]);
    let s5xx = i_field(http, &["status_5xx"]);
    let slow = i_field(http, &["slow_requests_gt_1s"]);
    let http_val = if loaded {
        total_req.to_string()
    } else {
        "—".to_string()
    };
    let http_detail = if loaded {
        crate::api::sbuf!(
            in_flight,
            " active · ",
            s4xx,
            " 4xx · ",
            s5xx,
            " 5xx · ",
            slow,
            " >1s"
        )
    } else {
        "Loading HTTP metrics...".to_string()
    };
    let http_tone = if s5xx > 0 {
        "danger"
    } else if slow > 0 {
        "warn"
    } else {
        ""
    };

    let ws = tel.get("websocket").unwrap_or(&Value::Null);
    let ws_ev = i_field(ws, &["ws_events_active"]);
    let ws_gl = i_field(ws, &["ws_globe_active"]);
    let ws_tot = i_field(ws, &["ws_total_connected"]);
    let ws_err = i_field(ws, &["ws_errors"]);
    let ws_val = if loaded {
        (ws_ev + ws_gl).to_string()
    } else {
        "—".to_string()
    };
    let ws_detail = if !loaded {
        "Loading WebSocket streams...".to_string()
    } else if ws_err > 0 {
        crate::api::sbuf!(
            ws_ev,
            " events · ",
            ws_gl,
            " globe · ",
            ws_tot,
            " total · ",
            ws_err,
            " err"
        )
    } else {
        crate::api::sbuf!(ws_ev, " events · ", ws_gl, " globe · ", ws_tot, " total")
    };

    d::el(
        "kpi-grid",
        vec![
            d::kpi_card("Runtime Uptime", uptime, uptime_detail),
            d::kpi_card("Memory RSS", rss_val, rss_detail),
            d::kpi_tone("HTTP Traffic & Errors", http_val, http_detail, http_tone),
            d::kpi_card("Live WebSockets", ws_val, ws_detail),
        ],
    )
}

fn render_mcp_card(
    app: AppState,
    cfg: RwSignal<Value>,
    mcp_tab: RwSignal<String>,
    mcp_audit: RwSignal<Vec<Value>>,
    audit_unavail: RwSignal<bool>,
) -> AnyView {
    let head = d::card_head(
        "MCP Control Plane",
        "Model Context Protocol bridge, security guardrails & recent tool audit log",
        vec![d::dyn_v_boxed(Box::new(move || {
            let c = cfg.get();
            let mcp_cfg = c.get("mcp").unwrap_or(&Value::Null);
            let web_cfg = c.get("web").unwrap_or(&Value::Null);
            let has_mods = !app.modules.get().is_empty();
            let mod_st = app.module_status("mcp");
            let (badge_tone, badge_lbl) = if has_mods {
                (mod_st.badge_tone(), mod_st.label().to_string())
            } else {
                ("info", "Checking...".to_string())
            };
            let enable_http = b_field(mcp_cfg, &["enable_http"])
                && (web_cfg.is_null() || b_field(web_cfg, &["enable_mcp_http"]));
            let enable_stdio = b_field(mcp_cfg, &["enable_stdio"]);
            d::el(
                "flex wrap",
                vec![
                    d::status_badge(badge_tone, badge_lbl),
                    d::status_badge(
                        if enable_http { "ok" } else { "info" },
                        if enable_http { "HTTP On" } else { "HTTP Off" }.to_string(),
                    ),
                    d::status_badge(
                        if enable_stdio { "ok" } else { "info" },
                        if enable_stdio {
                            "Stdio On"
                        } else {
                            "Stdio Off"
                        }
                        .to_string(),
                    ),
                ],
            )
        }))],
    );

    let guardrails = d::dyn_v_boxed(Box::new(move || {
        let c = cfg.get();
        let mcp_cfg = c.get("mcp").unwrap_or(&Value::Null);
        let read_only = b_field(mcp_cfg, &["read_only"]);
        let confirm_req = mcp_cfg
            .get("require_explicit_confirm_for_destructive")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let fence_untrusted = mcp_cfg
            .get("fence_untrusted_data")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let has_mcp_tok = mcp_cfg
            .get("auth_token")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty());
        let toolsets: Vec<String> = arr_field(mcp_cfg, &["toolsets"])
            .iter()
            .filter_map(|v| v.as_str().map(str::trim).filter(|s| !s.is_empty()))
            .map(ToString::to_string)
            .collect();
        let toolsets_badge = if toolsets.is_empty() {
            d::span_t("badge info", "Toolsets: All Active".to_string())
        } else {
            let joined = toolsets.join(", ");
            let cnt = toolsets.len();
            d::span_t_title(
                "badge accent",
                joined,
                crate::api::fmt_wrap("Toolsets: ", &(cnt), " scoped"),
            )
        };
        d::el(
            "flex wrap",
            vec![
                d::badge_icon(
                    if read_only { "ok" } else { "warn" },
                    if read_only {
                        "Read-Only (Fail-Closed)"
                    } else {
                        "Read / Write"
                    }
                    .to_string(),
                    if read_only {
                        IconKind::Lock
                    } else {
                        IconKind::Sliders
                    },
                ),
                d::badge_icon(
                    if confirm_req { "ok" } else { "warn" },
                    if confirm_req {
                        "Destructive Confirm Required"
                    } else {
                        "Destructive Confirm Optional"
                    }
                    .to_string(),
                    IconKind::Shield,
                ),
                d::status_badge(
                    if fence_untrusted { "ok" } else { "warn" },
                    if fence_untrusted {
                        "Untrusted Data Fencing"
                    } else {
                        "Data Fencing Off"
                    }
                    .to_string(),
                ),
                d::status_badge(
                    if has_mcp_tok { "accent" } else { "info" },
                    if has_mcp_tok {
                        "Auth: Dedicated MCP Token"
                    } else {
                        "Auth: Web Auth"
                    }
                    .to_string(),
                ),
                toolsets_badge,
            ],
        )
    }));

    let snippets = d::el(
        "subbox stack",
        vec![
            d::el(
                "row",
                vec![
                    d::el_role(
                        "segmented",
                        "tablist",
                        "MCP Quick-Connect Snippets".to_string(),
                        false,
                        vec![
                            d::tab_btn(mcp_tab, "endpoint", "Endpoint URL"),
                            d::tab_btn(mcp_tab, "json", "Claude / Cursor / AGY JSON"),
                            d::tab_btn(mcp_tab, "curl", "curl Probe"),
                        ],
                    ),
                    d::btn_boxed(
                        "btn sm primary",
                        "Copy Snippet".to_string(),
                        false,
                        Box::new(move || {
                            let snippet = mcp_snippet(
                                mcp_tab.get_untracked().as_str(),
                                &mcp_url_for(&cfg.get_untracked()),
                            );
                            copy_to_clipboard(app, snippet, "Copied MCP quick-connect snippet");
                        }),
                    ),
                ],
            ),
            d::pre_dyn(
                "code-block scroll-xs sensitive-text",
                Box::new(move || mcp_snippet(mcp_tab.get().as_str(), &mcp_url_for(&cfg.get()))),
            ),
            d::el(
                "field-hint",
                vec![
                    d::text("Never embed live tokens in shared configs — replace "),
                    d::span_t("mono", "<YOUR_MCP_TOKEN>".to_string()),
                    d::text(" with your MCP/Web bearer token. Static route/token or weakening edits require restart."),
                ],
            ),
        ],
    );

    let audit_log = d::dyn_v_boxed(Box::new(move || {
        let audit_rows = mcp_audit.get();
        let is_unavail = audit_unavail.get();
        let count_badge = if is_unavail {
            d::span_t("badge", "Audit endpoint unavailable".to_string())
        } else {
            d::span_t(
                "badge mono",
                crate::api::fmt_suf(&(audit_rows.len()), " entries"),
            )
        };
        let body = if audit_rows.is_empty() {
            d::empty_state(
                if is_unavail {
                    "MCP audit log unavailable"
                } else {
                    "No MCP tool calls recorded yet"
                },
                if is_unavail {
                    "The /api/v1/mcp/audit endpoint is disabled or not exposed on this daemon."
                } else {
                    "Tool invocations over HTTP or stdio appear here with dry-run, confirmation, and outcome status."
                },
            )
        } else {
            let rows: Vec<AnyView> = audit_rows
                .into_iter()
                .map(|r| {
                    let ts = short_iso_time(s_field(&r, &["created_at", "timestamp", "at"]));
                    let tool = s_field(&r, &["tool"]).to_string();
                    let action = s_field(&r, &["action"]).to_string();
                    let dry_run = b_field(&r, &["dry_run"]);
                    let confirmed = b_field(&r, &["confirmed"]);
                    let outcome = s_field(&r, &["outcome"]).to_string();
                    let detail = s_field(&r, &["detail"]).to_string();
                    let detail_title = detail.clone();
                    let tone = outcome_tone(&outcome);
                    let mut mode_kids = vec![d::status_badge(
                        if dry_run { "info" } else { "warn" },
                        if dry_run { "Dry-Run" } else { "Live" }.to_string(),
                    )];
                    if confirmed {
                        mode_kids.push(d::span_t("badge ok", "Confirmed".to_string()));
                    }
                    d::tr_cells(vec![
                        d::td_t("mono nowrap", ts),
                        d::td_t("mono", tool),
                        d::td_t("", action),
                        d::td_v("", d::el("flex wrap g-4", mode_kids)),
                        d::td_v("", d::status_badge(tone, outcome)),
                        d::td_v(
                            "maxw-280",
                            crate::views::ops::div_safe_title(
                                app,
                                "trunc sensitive-text",
                                detail_title,
                                detail,
                            ),
                        ),
                    ])
                })
                .collect();
            d::table_wrap(
                &["Time", "Tool", "Action", "Mode", "Outcome", "Detail"],
                "scroll-sm",
                rows,
            )
        };
        d::el(
            "stack g-8",
            vec![
                d::el(
                    "row",
                    vec![
                        d::strong_cls("fs-13", "Recent MCP Audit Log".to_string()),
                        count_badge,
                    ],
                ),
                body,
            ],
        )
    }));

    d::el("card", vec![head, guardrails, snippets, audit_log])
}

fn render_config_editor_card(
    app: AppState,
    cfg: RwSignal<Value>,
    form: CfgForm,
    cfg_saving: RwSignal<bool>,
    cfg_error: RwSignal<Option<String>>,
) -> AnyView {
    let save_cfg = move || {
        if cfg_saving.get_untracked() {
            return;
        }
        let patch = match form.patch() {
            Ok(patch) => patch,
            Err(e) => {
                cfg_error.set(Some(e));
                return;
            }
        };
        let next_lock = form.lock_mutations.get_untracked();
        let next_dry = form.guardian_dry_run.get_untracked();
        let next_disable_limits = form.disable_qbt_limits.get_untracked();
        let cur = cfg.get_untracked();
        if let Some(prompt) =
            config_guardrail_confirm(&cur, next_lock, next_dry, next_disable_limits)
        {
            app.danger_confirm.set(Some(crate::state::DangerConfirmReq {
                title: prompt.title.to_string(),
                subtitle: "PATCH /api/v1/config".to_string(),
                blast_summary: prompt.blast_summary,
                confirm_label: prompt.confirm_label.to_string(),
                ack_label: Some(prompt.ack_label.to_string()),
                endpoint: "/api/v1/config".to_string(),
                method: "PATCH".to_string(),
                payload: patch,
                on_done_msg: "Runtime configuration saved".to_string(),
            }));
            return;
        }
        cfg_error.set(None);
        cfg_saving.set(true);
        spawn_local(async move {
            match api_patch("/api/v1/config", patch).await {
                Ok(updated) => {
                    form.hydrate(&updated);
                    let _ = cfg.try_set(updated);
                    app.toast("ok", "Runtime configuration saved");
                    app.trigger_refresh();
                }
                Err(e) => {
                    let msg = e.to_string();
                    let _ = cfg_error.try_set(Some(msg.clone()));
                    app.toast("danger", msg);
                }
            }
            let _ = cfg_saving.try_set(false);
        });
    };

    let head = d::card_head(
        "Live Runtime Configuration",
        "Structured PATCH /api/v1/config (rolls back on error; web stop & static route/token edits need restart)",
        vec![
            d::show_if_boxed(
                Box::new(move || form.dirty.get()),
                Box::new(move || {
                    d::btn_boxed(
                        "btn sm",
                        "Discard".to_string(),
                        false,
                        Box::new(move || {
                            form.hydrate(&cfg.get_untracked());
                            cfg_error.set(None);
                        }),
                    )
                }),
            ),
            d::btn_busy_dis(
                "btn sm primary",
                "Save Configuration",
                "Saving...",
                Box::new(move || cfg_saving.get()),
                Box::new(move || cfg_saving.get() || cfg.get().is_null()),
                Box::new(save_cfg),
            ),
        ],
    );

    let lock_banner = d::dyn_v_boxed(Box::new(move || {
        let locked = cfg
            .get()
            .pointer("/general/lock_runtime_mutations")
            .and_then(Value::as_bool)
            == Some(true);
        if !locked {
            return d::empty();
        }
        d::el(
            "banner warn",
            vec![d::span_kids(
                "flex",
                vec![
                    d::icon(IconKind::Lock, 15),
                    d::span_kids(
                        "",
                        vec![
                            d::strong_t("Runtime mutations are locked".to_string()),
                            d::text(" — settings cannot be changed here. To unlock, stop Monarr, run monarr unlock-mutations, set lock_runtime_mutations = false in monarr.toml and start it again."),
                        ],
                    ),
                ],
            )],
        )
    }));

    let err_banner = d::show_if_boxed(
        Box::new(move || cfg_error.get().is_some()),
        Box::new(move || {
            d::el_role(
                "banner danger",
                "alert",
                String::new(),
                false,
                vec![
                    d::dyn_v_boxed(Box::new(move || {
                        d::span_t("", cfg_error.get().unwrap_or_default())
                    })),
                    d::btn_boxed(
                        "btn xs",
                        "Dismiss".to_string(),
                        false,
                        Box::new(move || cfg_error.set(None)),
                    ),
                ],
            )
        }),
    );

    let col_safety = d::el(
        "subbox stack",
        vec![
            d::strong_cls("fs-13", "Safety & Guardrails".to_string()),
            cfg_checkbox(
                "Lock runtime mutations (shadow mode)",
                form.lock_mutations,
                form.dirty,
            ),
            d::show_if_boxed(
                Box::new(move || form.lock_mutations.get()),
                Box::new(|| {
                    d::div_t(
                        "field-hint",
                        "Once saved, this page cannot turn the lock off. Stop Monarr and run monarr unlock-mutations to release it.".to_string(),
                    )
                }),
            ),
            cfg_checkbox(
                "Guardian dry-run (simulate prunes)",
                form.guardian_dry_run,
                form.dirty,
            ),
            d::dyn_v_boxed(Box::new(move || {
                let hard_lock = cfg
                    .get()
                    .pointer("/guardian/lock_dry_run")
                    .and_then(Value::as_bool)
                    == Some(true);
                if hard_lock {
                    d::div_t(
                        "field-hint",
                        "guardian.lock_dry_run is active in monarr.toml.".to_string(),
                    )
                } else {
                    d::empty()
                }
            })),
            cfg_checkbox(
                "Disable qBit default share limits",
                form.disable_qbt_limits,
                form.dirty,
            ),
        ],
    );

    let col_web = d::el(
        "subbox stack",
        vec![
            d::strong_cls("fs-13", "Web & Integrations".to_string()),
            cfg_checkbox(
                "Enable Torznab proxy (/torznab)",
                form.torznab_proxy,
                form.dirty,
            ),
            d::el(
                "sensitive-text",
                vec![d::dyn_v_boxed(Box::new(move || {
                    // The running daemon refuses a new assistant address, and one
                    // refused key rejects the whole save.
                    let url = cfg
                        .get()
                        .pointer("/web/assistant_url")
                        .and_then(Value::as_str)
                        .unwrap_or("not set")
                        .to_string();
                    d::el(
                        "field",
                        vec![
                            d::strong_cls("fs-12", "Assistant Sidecar URL".to_string()),
                            d::span_t("mono", url),
                            d::div_t(
                                "field-hint",
                                "Change web.assistant_url in monarr.toml and restart.".to_string(),
                            ),
                        ],
                    )
                }))],
            ),
            d::el(
                "sensitive-text",
                vec![cfg_url_field(
                    "cfg-tv-gateway-url",
                    "TV Gateway URL",
                    "http://127.0.0.1:8765",
                    form.tv_gateway_url,
                    form.dirty,
                )],
            ),
        ],
    );

    let col_storage = d::el(
        "subbox stack",
        vec![
            d::strong_cls("fs-13", "Storage & Media".to_string()),
            d::el(
                "field",
                vec![
                    d::label_for("cfg-import-mode", "Import Mode".to_string()),
                    d::select_ex(
                        "cfg-import-mode",
                        "input-sm",
                        "",
                        Box::new(move || form.import_mode.get()),
                        Box::new(move |v| {
                            form.import_mode.set(v);
                            form.dirty.set(true);
                        }),
                        Box::new(|| {
                            [
                                ("hardlink_or_copy", "hardlink_or_copy (Recommended)"),
                                ("hardlink", "hardlink (Strict)"),
                                ("copy", "copy"),
                                ("move", "move"),
                                ("reflink", "reflink"),
                                ("symlink", "symlink"),
                            ]
                            .into_iter()
                            .map(|(v, l)| (v.to_string(), l.to_string()))
                            .collect()
                        }),
                    ),
                ],
            ),
            cfg_checkbox(
                "Read local poster/fanart sidecars",
                form.sidecar_read,
                form.dirty,
            ),
            cfg_checkbox(
                "Write local poster/fanart sidecars",
                form.sidecar_write,
                form.dirty,
            ),
        ],
    );

    let raw_cfg = d::dyn_v_boxed(Box::new(move || {
        let c = cfg.get();
        if c.is_null() {
            return d::empty();
        }
        let pretty = crate::json_lite::to_string_pretty(&c).unwrap_or_default();
        let pretty_copy = pretty.clone();
        d::details_box(
            "debug-raw",
            "",
            d::text("Full Effective Configuration (Redacted JSON)"),
            vec![d::el(
                "stack mt-8",
                vec![
                    d::el(
                        "row",
                        vec![
                            d::span_t(
                                "field-hint",
                                "All SecretString credentials are automatically redacted."
                                    .to_string(),
                            ),
                            d::btn_boxed(
                                "btn xs",
                                "Copy JSON".to_string(),
                                false,
                                Box::new(move || {
                                    copy_to_clipboard(
                                        app,
                                        pretty_copy.clone(),
                                        "Copied redacted configuration JSON",
                                    );
                                }),
                            ),
                        ],
                    ),
                    d::pre_dyn(
                        "code-block sensitive-text scroll-md",
                        Box::new(move || pretty.clone()),
                    ),
                ],
            )],
        )
    }));

    d::el(
        "card",
        vec![
            head,
            lock_banner,
            err_banner,
            d::el("three-col", vec![col_safety, col_web, col_storage]),
            raw_cfg,
        ],
    )
}

fn render_routes_card(tel: RwSignal<Value>, route_filter: RwSignal<String>) -> AnyView {
    d::el(
        "card",
        vec![
            d::card_head(
                "Route Performance & Latency",
                "Top normalized HTTP routes sorted by peak latency (>=500ms or 5xx highlighted)",
                vec![d::input_sig(
                    "search",
                    "input-sm mw-190",
                    "Filter routes...",
                    route_filter,
                )],
            ),
            d::dyn_v_boxed(Box::new(move || {
                let t = tel.get();
                let q = route_filter.get().trim().to_ascii_lowercase();
                let filtered: Vec<Value> = arr_field(&t, &["routes"])
                    .iter()
                    .filter(|r| {
                        q.is_empty() || s_field(r, &["route"]).to_ascii_lowercase().contains(&q)
                    })
                    .cloned()
                    .collect();
                let slow_cnt = filtered
                    .iter()
                    .filter(|r| i_field(r, &["max_ms"]) >= 500)
                    .count();
                let err5_cnt = filtered
                    .iter()
                    .filter(|r| i_field(r, &["errors_5xx"]) > 0)
                    .count();

                if filtered.is_empty() {
                    return d::empty_state(
                        if t.is_null() {
                            "Loading route telemetry..."
                        } else {
                            "No matching HTTP routes"
                        },
                        "",
                    );
                }

                let mut badges = vec![d::span_t(
                    "badge mono",
                    crate::api::fmt_suf(&(filtered.len()), " routes"),
                )];
                if slow_cnt > 0 {
                    badges.push(d::status_badge(
                        "warn",
                        crate::api::fmt_suf(&(slow_cnt), " slow (>=500ms)"),
                    ));
                }
                if err5_cnt > 0 {
                    badges.push(d::status_badge(
                        "danger",
                        crate::api::fmt_suf(&(err5_cnt), " with 5xx"),
                    ));
                }

                let rows: Vec<AnyView> = filtered
                    .into_iter()
                    .map(|r| {
                        let route = s_field(&r, &["route"]).to_string();
                        let count = i_field(&r, &["count"]);
                        let avg_ms = f_field(&r, &["avg_ms"]);
                        let max_ms = i_field(&r, &["max_ms"]);
                        let e4 = i_field(&r, &["errors_4xx"]);
                        let e5 = i_field(&r, &["errors_5xx"]);
                        let is_5xx = e5 > 0;
                        let is_slow = max_ms >= 500;
                        let row_cls = if is_5xx {
                            "bg-danger"
                        } else if is_slow {
                            "bg-warn"
                        } else {
                            ""
                        };
                        let route_title = route.clone();
                        let max_cell = if max_ms >= 1000 {
                            d::span_t("badge danger mono", crate::api::fmt_suf(&(max_ms), " ms"))
                        } else if is_slow {
                            d::span_t("badge warn mono", crate::api::fmt_suf(&(max_ms), " ms"))
                        } else {
                            d::span_t("", crate::api::fmt_suf(&(max_ms), " ms"))
                        };
                        let e5_cell = if is_5xx {
                            d::span_t("badge danger mono", e5.to_string())
                        } else {
                            d::span_t("", "0".to_string())
                        };
                        d::tr_cls(
                            row_cls,
                            vec![
                                d::td_t_title("mono trunc maxw-200", route_title, route),
                                d::td_t("mono", count.to_string()),
                                d::td_t("mono", fmt_fixed1(avg_ms)),
                                d::td_v("mono", max_cell),
                                d::td_t("mono", e4.to_string()),
                                d::td_v("mono", e5_cell),
                            ],
                        )
                    })
                    .collect();

                d::el(
                    "stack",
                    vec![
                        d::el("flex wrap", badges),
                        d::table_wrap(
                            &["Route", "Reqs", "Avg ms", "Max ms", "4xx", "5xx"],
                            "scroll-lg",
                            rows,
                        ),
                    ],
                )
            })),
        ],
    )
}

fn render_errors_panel(
    app: AppState,
    web_errors: RwSignal<Value>,
    tel: RwSignal<Value>,
    errors_unavail: RwSignal<bool>,
    busy_fp: RwSignal<Option<String>>,
) -> AnyView {
    let auto_rem_busy = d::sig_bool(false);
    let auto_rem_chk = d::check_ex(
        "Auto-Remediate",
        Box::new(move || {
            let err_snap = web_errors.get();
            let t = tel.get();
            err_snap
                .get("auto_remediate_enabled")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| b_field(&t, &["auto_remediate_enabled"]))
        }),
        Box::new(move || errors_unavail.get() || auto_rem_busy.get()),
        Box::new(move |next| {
            if auto_rem_busy.get_untracked() {
                return;
            }
            auto_rem_busy.set(true);
            spawn_local(async move {
                match api_post(
                    "/api/v1/web/errors/config",
                    json!({ "auto_remediate_enabled": next }),
                )
                .await
                {
                    Ok(v) => {
                        let _ = web_errors.try_set(v);
                        app.toast(
                            "ok",
                            if next {
                                "Auto-remediate enabled"
                            } else {
                                "Auto-remediate paused until Monarr restarts"
                            },
                        );
                    }
                    Err(e) => {
                        app.toast("danger", e.to_string());
                        app.trigger_refresh();
                    }
                }
                let _ = auto_rem_busy.try_set(false);
            });
        }),
    );

    d::el(
        "card",
        vec![
            d::card_head(
                "Active Site Errors",
                "HTTP 5xx, slow routes & browser telemetry incidents",
                vec![auto_rem_chk],
            ),
            d::dyn_v_boxed(Box::new(move || {
                let err_snap = web_errors.get();
                let unavail = errors_unavail.get();
                let active_items: Vec<Value> = arr_field(&err_snap, &["items"])
                    .iter()
                    .filter(|it| !b_field(it, &["dismissed"]))
                    .cloned()
                    .collect();

                // An old empty list does not show that nothing is wrong now.
                if unavail && active_items.is_empty() {
                    return d::empty_state(
                        "Site errors endpoint unavailable",
                        "Could not query /api/v1/web/errors on this daemon.",
                    );
                }

                if active_items.is_empty() {
                    return d::el(
                        "banner ok",
                        vec![d::span_kids(
                            "flex",
                            vec![
                                d::icon(IconKind::Check, 16),
                                d::span_kids(
                                    "",
                                    vec![
                                        d::strong_t("0 active errors".to_string()),
                                        d::text(" — HTTP routes and UI telemetry are healthy."),
                                    ],
                                ),
                            ],
                        )],
                    );
                }

                d::el(
                    "stack",
                    active_items
                        .into_iter()
                        .map(|it| {
                            let fp = s_field(&it, &["fingerprint"]).to_string();
                            let sev = s_field(&it, &["severity"]).to_string();
                            let kind = s_field(&it, &["kind"]).to_string();
                            let route = s_field(&it, &["route_or_tab"]).to_string();
                            let msg = s_field(&it, &["message"]).to_string();
                            let cnt = i_field(&it, &["count"]).max(1);
                            let last = short_iso_time(s_field(&it, &["last_seen"]));
                            let stage = s_field(&it, &["remediation_stage"]).to_string();
                            let summary = s_field(&it, &["summary", "root_cause"]).to_string();
                            let sev_tone = if sev.eq_ignore_ascii_case("warning") {
                                "warn"
                            } else {
                                "danger"
                            };
                            let fp_rem = fp.clone();
                            let fp_dis = fp.clone();
                            let fp_dis_cmp = fp.clone();
                            let fp_cmp = fp;

                            let mut badges = vec![d::status_badge(
                                sev_tone,
                                if sev.is_empty() {
                                    "error".to_string()
                                } else {
                                    sev
                                },
                            )];
                            if !kind.is_empty() {
                                badges.push(d::span_t("badge mono", kind));
                            }
                            if !route.is_empty() {
                                badges.push(d::span_t("badge mono error-route", route));
                            }
                            badges.push(d::span_t("badge mono", crate::api::fmt_suf(&(cnt), "x")));
                            if !stage.is_empty() && stage != "none" {
                                badges.push(d::span_t("badge accent", stage));
                            }

                            let mut card_kids = vec![
                                d::el(
                                    "row",
                                    vec![
                                        d::el("flex wrap g-6", badges),
                                        d::span_t("field-hint mono", last),
                                    ],
                                ),
                                d::sensitive(msg),
                            ];
                            if !summary.is_empty() {
                                card_kids.push(d::div_t("field-hint sensitive-text", summary));
                            }
                            card_kids.push(d::el(
                                "flex wrap",
                                vec![
                                    d::btn_dis_fn(
                                        "btn xs primary",
                                        "Remediate",
                                        Box::new(move || {
                                            busy_fp.get().as_deref() == Some(fp_cmp.as_str())
                                        }),
                                        "",
                                        Box::new(move || {
                                            if busy_fp.get_untracked().is_some() {
                                                return;
                                            }
                                            let f = fp_rem.clone();
                                            busy_fp.set(Some(f.clone()));
                                            spawn_local(async move {
                                                match api_post(
                                                    &crate::api::fmt_wrap(
                                                        "/api/v1/web/errors/",
                                                        &(url_encode(&f)),
                                                        "/remediate",
                                                    ),
                                                    json!({}),
                                                )
                                                .await
                                                {
                                                    Ok(_) => {
                                                        app.toast("ok", "Remediation dispatched");
                                                        app.trigger_refresh();
                                                    }
                                                    Err(e) => app.toast("danger", e.to_string()),
                                                }
                                                let _ = busy_fp.try_set(None);
                                            });
                                        }),
                                    ),
                                    d::btn_dis_fn(
                                        "btn xs",
                                        "Dismiss",
                                        Box::new(move || {
                                            busy_fp.get().as_deref() == Some(fp_dis_cmp.as_str())
                                        }),
                                        "",
                                        Box::new(move || {
                                            if busy_fp.get_untracked().is_some() {
                                                return;
                                            }
                                            let f = fp_dis.clone();
                                            busy_fp.set(Some(f.clone()));
                                            spawn_local(async move {
                                                match api_post(
                                                    &crate::api::fmt_wrap(
                                                        "/api/v1/web/errors/",
                                                        &(url_encode(&f)),
                                                        "/dismiss",
                                                    ),
                                                    json!({}),
                                                )
                                                .await
                                                {
                                                    Ok(v) => {
                                                        let _ = web_errors.try_set(v);
                                                        app.toast("ok", "Error dismissed");
                                                        app.trigger_refresh();
                                                    }
                                                    Err(e) => app.toast("danger", e.to_string()),
                                                }
                                                let _ = busy_fp.try_set(None);
                                            });
                                        }),
                                    ),
                                ],
                            ));
                            d::el("subbox stack", card_kids)
                        })
                        .collect(),
                )
            })),
        ],
    )
}

pub fn system_workspace() -> AnyView {
    let app = expect_context::<AppState>();
    let cfg = d::sig_null();
    let tel = d::sig_null();
    let web_errors = d::sig_null();
    let errors_unavail = d::sig_bool(false);
    let mcp_audit = d::sig_vals();
    let audit_unavail = d::sig_bool(false);
    let mcp_tab = d::sig_str("endpoint");
    let route_filter = d::sig_str("");
    let cfg_saving = d::sig_bool(false);
    let cfg_error = d::sig_opt_str();
    let cfg_load_err = d::sig_opt_str();
    let tel_load_err = d::sig_opt_str();
    let sys_seq = RwSignal::new(0u64);
    let busy_fp = d::sig_opt_str();
    let form = CfgForm::new();

    Effect::new(move |_| {
        let _tick = app.refresh_tick.get();
        let seq = sys_seq.get_untracked().wrapping_add(1);
        sys_seq.set(seq);
        leptos::task::spawn_local_scoped_with_cancellation(async move {
            match api_get("/api/v1/config").await {
                Ok(v) => {
                    if sys_seq.try_get_untracked() != Some(seq) {
                        return;
                    }
                    if !form.dirty.try_get_untracked().unwrap_or(true) || form.saved(&v) {
                        form.hydrate(&v);
                    }
                    let _ = cfg.try_set(v);
                    let _ = cfg_load_err.try_set(None);
                }
                Err(e) => {
                    if sys_seq.try_get_untracked() == Some(seq) {
                        let _ = cfg_load_err.try_set(Some(e.to_string()));
                    }
                }
            }
            match api_get("/api/v1/web/telemetry").await {
                Ok(v) => {
                    if sys_seq.try_get_untracked() == Some(seq) {
                        let _ = tel.try_set(v);
                        let _ = tel_load_err.try_set(None);
                    }
                }
                Err(e) => {
                    if sys_seq.try_get_untracked() == Some(seq) {
                        let _ = tel_load_err.try_set(Some(e.to_string()));
                    }
                }
            }
            match api_get("/api/v1/web/errors").await {
                Ok(v) => {
                    if sys_seq.try_get_untracked() == Some(seq) {
                        let _ = web_errors.try_set(v);
                        let _ = errors_unavail.try_set(false);
                    }
                }
                Err(_) => {
                    if sys_seq.try_get_untracked() == Some(seq) {
                        let _ = errors_unavail.try_set(true);
                    }
                }
            }
            match api_get("/api/v1/mcp/audit?limit=50").await {
                Ok(v) => {
                    if sys_seq.try_get_untracked() == Some(seq) {
                        let _ = mcp_audit.try_set(
                            arr_field(&v, &["items", "audit", "rows", "entries"]).to_vec(),
                        );
                        let _ = audit_unavail.try_set(false);
                    }
                }
                Err(_) => {
                    if sys_seq.try_get_untracked() == Some(seq) {
                        let _ = audit_unavail.try_set(true);
                    }
                }
            }
        });
    });

    let readiness = d::sig_null();
    let fallback_rss =
        Signal::derive(move || tel.get().get("process_rss_bytes").and_then(Value::as_u64));
    d::el(
        "page-wrap",
        vec![
            d::dyn_v_boxed(Box::new(move || {
                let mut banners = Vec::new();
                if let Some(err) = cfg_load_err.get() {
                    banners.push(d::el_role(
                        "banner danger",
                        "alert",
                        String::new(),
                        false,
                        vec![
                            d::span_t(
                                "sensitive-text",
                                crate::api::fmt_pre("Could not load /api/v1/config: ", &err),
                            ),
                            d::btn("btn xs", "Retry", move || app.trigger_refresh()),
                        ],
                    ));
                }
                if let Some(err) = tel_load_err.get() {
                    banners.push(d::el_role(
                        "banner warn",
                        "alert",
                        String::new(),
                        false,
                        vec![
                            d::span_t(
                                "sensitive-text",
                                crate::api::fmt_pre("Could not load /api/v1/web/telemetry: ", &err),
                            ),
                            d::btn("btn xs", "Retry", move || app.trigger_refresh()),
                        ],
                    ));
                }
                if banners.is_empty() {
                    d::empty()
                } else {
                    d::el("stack g-8", banners)
                }
            })),
            d::dyn_v_boxed(Box::new(move || {
                render_health_kpis(&tel.get(), &readiness.get())
            })),
            super::readiness::panel(app, true, readiness, Some(fallback_rss)),
            super::overview::event_viewer(app),
            render_mcp_card(app, cfg, mcp_tab, mcp_audit, audit_unavail),
            render_config_editor_card(app, cfg, form, cfg_saving, cfg_error),
            d::el(
                "two-col",
                vec![
                    render_routes_card(tel, route_filter),
                    render_errors_panel(app, web_errors, tel, errors_unavail, busy_fp),
                ],
            ),
        ],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enabling_lock_runtime_mutations_requires_explicit_cli_unlock_confirmation() {
        let base = json!({
            "general": { "lock_runtime_mutations": false },
            "guardian": { "dry_run": true, "disable_qbt_default_share_limits": false }
        });
        assert_eq!(config_guardrail_confirm(&base, false, true, false), None);

        let lock_prompt = config_guardrail_confirm(&base, true, true, false)
            .expect("enabling lock_runtime_mutations must open danger_confirm");
        assert_eq!(lock_prompt.title, "Lock runtime mutations?");
        assert!(lock_prompt
            .blast_summary
            .contains("monarr unlock-mutations"));
        assert!(lock_prompt.ack_label.contains("monarr unlock-mutations"));

        // Already locked -> keeping locked does not re-prompt for lock alone.
        let locked = json!({
            "general": { "lock_runtime_mutations": true },
            "guardian": { "dry_run": true, "disable_qbt_default_share_limits": false }
        });
        assert_eq!(config_guardrail_confirm(&locked, true, true, false), None);

        // Weakening Guardian dry_run still prompts as before.
        let dry_prompt = config_guardrail_confirm(&base, false, false, false)
            .expect("disabling dry_run must open danger_confirm");
        assert_eq!(dry_prompt.title, "Weaken Guardian safety guardrails?");
        assert!(dry_prompt.blast_summary.contains("Guardian dry-run"));

        // Simultaneous lock + weakening dry_run cites both impacts.
        let combo = config_guardrail_confirm(&base, true, false, true)
            .expect("combined lock + guardian change must open danger_confirm");
        assert!(combo.blast_summary.contains("monarr unlock-mutations"));
        assert!(combo.blast_summary.contains("Guardian dry-run"));
        assert!(combo.blast_summary.contains("share limits"));
    }
}
