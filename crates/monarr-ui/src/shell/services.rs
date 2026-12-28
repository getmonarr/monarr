use super::*;
use crate::api::spawn_req_res;
use crate::state::OpsTab;

#[derive(Clone, Copy)]
pub(crate) struct Protection {
    hnr: i64,
    bonus: i64,
    tag: i64,
    hardlink: i64,
    pub pending: i64,
}

impl Protection {
    fn total(self) -> i64 {
        self.hnr + self.bonus + self.tag + self.hardlink
    }

    fn from_audit(v: &Value) -> Option<Self> {
        if s_field(v, &["generated_at"]).is_empty()
            || v.get("hydration_degraded")?.as_bool()?
            || v.get("total_transfers")?.as_u64()? == 0
        {
            return None;
        }
        Some(Self {
            hnr: v.get("protected_hnr_count")?.as_i64()?,
            bonus: v.get("protected_bonus_count")?.as_i64()?,
            tag: v.get("protected_tag_count")?.as_i64()?,
            hardlink: v.get("protected_hardlink_count")?.as_i64()?,
            pending: v.get("eligible_prune_count")?.as_i64()?
                + v.get("unregistered_count")?.as_i64()?,
        })
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Indexers {
    pub issues: usize,
    pub enabled: usize,
}

impl Indexers {
    fn from_report(v: &Value) -> Option<Self> {
        let items = v
            .as_array()
            .or_else(|| v.get("indexers")?.as_array())
            .or_else(|| v.get("items")?.as_array())?;
        let enabled = items.iter().filter(|i| b_field(i, &["enabled"]));
        let issues = enabled
            .clone()
            .filter(|i| {
                !s_field(i, &["circuit_open_until"]).is_empty()
                    || i_field(i, &["consecutive_failures"]) > 0
            })
            .count();
        Some(Self {
            issues,
            enabled: enabled.count(),
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SwarmSummary {
    pub urgent_count: usize,
    pub standing_state: u8,
    pub lease_ttl_secs: i64,
}

impl SwarmSummary {
    fn from_status(v: &Value) -> Option<Self> {
        let urgent_count = i_field(v, &["urgent_count"]).max(0) as usize;
        let standing_state = i_field(v, &["standing_state"]).clamp(0, 2) as u8;
        let lease_ttl_secs = i_field(v, &["lease_ttl_secs"]);
        Some(Self {
            urgent_count,
            standing_state,
            lease_ttl_secs,
        })
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) struct Reports {
    pub guardian: Option<Protection>,
    pub indexers: Option<Indexers>,
    pub swarm: Option<SwarmSummary>,
}

// One set of reads per admin session, shared by the bar and Home's alerts.
// Replacing the module list (including via the popover) also refreshes the reports.
pub(crate) fn provide(app: AppState) {
    let reports = RwSignal::new(Reports::default());
    provide_context(reports);
    let generation = RwSignal::new(0u64);
    Effect::new(move |_| {
        let _ = app.refresh_tick.get();
        let request = generation.get_untracked().wrapping_add(1);
        generation.set(request);
        if app.module_active("guardian") {
            spawn_req_res(
                "GET",
                "/api/v1/guardian/audit?summary=true".into(),
                None,
                Box::new(move |res| {
                    if generation.try_get_untracked() == Some(request) {
                        reports.update(|r| {
                            r.guardian = res.ok().as_ref().and_then(Protection::from_audit)
                        });
                    }
                }),
            );
        } else {
            reports.update(|r| r.guardian = None);
        }
        if app.module_active("indexers") {
            spawn_req_res(
                "GET",
                "/api/v1/indexers".into(),
                None,
                Box::new(move |res| {
                    if generation.try_get_untracked() == Some(request) {
                        reports.update(|r| {
                            r.indexers = res.ok().as_ref().and_then(Indexers::from_report)
                        });
                    }
                }),
            );
        } else {
            reports.update(|r| r.indexers = None);
        }
        if app.module_active("swarm") {
            spawn_req_res(
                "GET",
                "/api/v1/swarm/status".into(),
                None,
                Box::new(move |res| {
                    if generation.try_get_untracked() == Some(request) {
                        reports.update(|r| {
                            r.swarm = res.ok().as_ref().and_then(SwarmSummary::from_status)
                        });
                    }
                }),
            );
        } else {
            reports.update(|r| r.swarm = None);
        }
    });
}

pub(super) fn button(app: AppState) -> AnyView {
    let reports = expect_context::<RwSignal<Reports>>();
    let counts = Memo::new(move |_| app.module_counts());
    let warning =
        move || counts.get().2 > 0 || reports.get().indexers.is_some_and(|i| i.issues > 0);
    view! {
        <button class="btn sm ghost service-status" class:warning=warning type="button"
            title="Service status" aria-haspopup="dialog"
            aria-expanded=move || app.modules_popover_open.get().to_string()
            on:click=move |_| {
                app.speed_popover_open.set(false);
                app.display_popover_open.set(false);
                app.modules_popover_open.update(|v| *v = !*v);
            }
        >
            {move || {
                let Reports {
                    guardian,
                    indexers,
                    swarm: _,
                } = reports.get();
                let (running, compiled, _, _) = counts.get();
                let (tone, icon) = if warning() {
                    ("fg-warn", IconKind::Warn)
                } else if compiled > 0 && running == compiled && guardian.is_some()
                    && indexers.is_some_and(|i| i.enabled > 0) {
                    ("fg-ok", IconKind::Check)
                } else {
                    ("", IconKind::Info)
                };
                let modules = if compiled == 0 { "—".into() } else { format!("{running}/{compiled}") };
                let access = match indexers {
                    Some(i) if i.enabled > 0 => format!("{}/{}", i.enabled - i.issues, i.enabled),
                    Some(_) => "0".into(),
                    None => "—".into(),
                };
                let protected = guardian.map_or_else(|| "—".into(), |g| g.total().to_string());
                let label = if warning() { "Service issues" } else { "Service status" };
                view! {
                    <span class=tone>{dom::icon(icon, 15)}</span>
                    <span class="sr-only">{format!("{label} · {modules} modules running · {access} indexers without issues · {protected} protected")}</span>
                    <span aria-hidden="true" class="service-label">{label}</span>
                }
            }}
                    </button>
    }.into_any()
}

fn service_row(
    app: AppState,
    name: &'static str,
    detail: impl Fn() -> String + Send + Sync + 'static,
    label: &'static str,
    open: impl Fn() + Send + Sync + 'static,
) -> AnyView {
    view! {
        <div class="service-row">
            <div><strong>{name}</strong><div class="field-hint">{detail}</div></div>
            {dom::btn("btn sm", label, move || { app.modules_popover_open.set(false); open(); })}
        </div>
    }
    .into_any()
}

pub(crate) fn details(app: AppState) -> AnyView {
    let reports = expect_context::<RwSignal<Reports>>();
    let inactive = move |id| {
        if app.modules.with(Vec::is_empty) {
            "Status unavailable"
        } else {
            app.module_status(id).label()
        }
        .to_string()
    };
    dom::el(
        "service-details",
        vec![
            service_row(
                app,
                "Modules",
                move || {
                    let (running, compiled, degraded, _) = app.module_counts();
                    if app.modules.with(Vec::is_empty) {
                        "Status unavailable".into()
                    } else {
                        if degraded == 0 {
                            format!("{running} of {compiled} running")
                        } else {
                            format!("{running} of {compiled} running · {degraded} need attention")
                        }
                    }
                },
                "Manage modules",
                move || app.open_modules(""),
            ),
            service_row(
                app,
                "Search sources",
                move || {
                    if !app.module_active("indexers") {
                        return inactive("indexers");
                    }
                    reports.get().indexers.map_or_else(
                        || "Report unavailable".into(),
                        |i| {
                            if i.enabled == 0 && i.issues == 0 {
                                "No search sources enabled".into()
                            } else {
                                format!("{} enabled · {} reporting issues", i.enabled, i.issues)
                            }
                        },
                    )
                },
                "Open sources",
                move || app.navigate(Route::Settings(SettingsTab::Indexers)),
            ),
            service_row(
                app,
                "Seeding protection",
                move || {
                    if !app.module_active("guardian") {
                        return inactive("guardian");
                    }
                    reports.get().guardian.map_or_else(
                        || "Waiting for a transfer check".into(),
                        |g| format!("{} protected transfers", g.total()),
                    )
                },
                "Review protection",
                move || app.navigate(Route::Ops(OpsTab::Guardian)),
            ),
        ],
    )
}
