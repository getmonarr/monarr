//! Setup is a set of checks for the selected task. A saved URL is never a probe.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Goal {
    Download,
    Monitor,
    Browse,
    Stage,
    Share,
}

impl Goal {
    pub(super) fn chosen(key: &str, private_only: bool) -> Self {
        match key {
            "library" => Self::Browse,
            "monitor" => Self::Monitor,
            "stage" => Self::Stage,
            "share" => Self::Share,
            "" if private_only => Self::Stage,
            _ => Self::Download,
        }
    }
    pub(super) fn private(self) -> bool {
        matches!(self, Self::Stage | Self::Share)
    }
    pub(super) fn key(self) -> &'static str {
        match self {
            Self::Download => "download",
            Self::Monitor => "monitor",
            Self::Browse => "library",
            Self::Stage => "stage",
            Self::Share => "share",
        }
    }
    pub(super) fn meter(
        self,
        folders: bool,
        client: bool,
        source: bool,
        metadata: bool,
    ) -> (i64, i64, &'static str) {
        match self {
            Self::Download => {
                let done = [folders, client, source, metadata]
                    .into_iter()
                    .filter(|v| *v)
                    .count() as i64;
                let hint = if !folders {
                    "Choose library and download folders that Monarr can read."
                } else if !client {
                    "Connect the app that will handle downloads. It needs permission to add files."
                } else if !source {
                    "Connect and test a search source."
                } else if !metadata {
                    "Verify the TMDB key in the vault for titles and artwork."
                } else {
                    "Search for a title and review the releases before downloading."
                };
                (done, 4, hint)
            }
            Self::Browse => (
                i64::from(folders),
                1,
                if folders {
                    "Open Library to view saved titles or import your folders."
                } else {
                    "Choose a library folder Monarr can read."
                },
            ),
            Self::Monitor => (
                i64::from(client),
                1,
                if client {
                    "Open Transfers to see progress. Monitoring does not start a download."
                } else {
                    "Check the client connection. Read-only access is enough to monitor transfers."
                },
            ),
            Self::Stage => (
                i64::from(client),
                1,
                if client {
                    "Open Transfers and add a private Mycelium torrent with Start paused selected."
                } else {
                    "Check Mycelium and the server's write permissions. Staging can work offline."
                },
            ),
            Self::Share => (
                i64::from(client),
                1,
                if client {
                    "Open Transfers and choose Resume on the item you want to share."
                } else {
                    "Check the Mycelium peer connection and sharing hold before resuming."
                },
            ),
        }
    }
}

pub(super) fn swarm_goal_visible(modules: &[Value], status: &Value) -> bool {
    if !modules.is_empty() {
        crate::state::module_active_in(modules, "swarm")
    } else if !status.is_null() {
        status
            .pointer("/modules/swarm")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    } else {
        false
    }
}

pub(super) fn current(app: AppState, choice: RwSignal<String>) -> Goal {
    let swarm_on = app
        .modules
        .with(|m| app.status.with(|s| swarm_goal_visible(m, s)));
    let chosen = Goal::chosen(
        &choice.get(),
        swarm_on && !app.module_active("bt-external") && !app.module_active("usenet"),
    );
    if chosen.private() && !swarm_on {
        Goal::Download
    } else {
        chosen
    }
}

pub(super) fn selector(choice: RwSignal<String>, app: AppState) -> AnyView {
    d::el2(
        "field",
        d::label_for("setup-goal", "What do you want to do?".into()),
        d::select_ex(
            "setup-goal",
            "select",
            "",
            Box::new(move || current(app, choice).key().into()),
            Box::new(move |key| {
                crate::api::set_stored("monarr_setup_goal", &key, false);
                choice.set(key);
            }),
            Box::new(move || {
                let mut opts = vec![
                    ("download".into(), "Find and download titles".into()),
                    ("monitor".into(), "Monitor existing downloads".into()),
                    ("library".into(), "Browse my existing library".into()),
                ];
                if app
                    .modules
                    .with(|m| app.status.with(|s| swarm_goal_visible(m, s)))
                {
                    opts.push((
                        "stage".into(),
                        "Save a private Mycelium torrent for later".into(),
                    ));
                    opts.push(("share".into(), "Share files with Mycelium".into()));
                }
                opts
            }),
        ),
    )
}

pub(super) fn folders_ready(ob: &Value, goal: Goal) -> bool {
    let ready = |name: &str| {
        let Some(folder) = ob.get("folders").and_then(|v| v.get(name)) else {
            return false;
        };
        let total = i_field(folder, &["configured"]);
        total > 0 && i_field(folder, &["readable"]) == total
    };
    ready("media") && (goal == Goal::Browse || ready("downloads"))
}

pub(super) fn checked_source(indexers: &Value) -> Option<&Value> {
    arr_field(indexers, &["items"])
        .iter()
        .filter(|s| {
            b_field(s, &["enabled"])
                && b_field(s, &["searchable"])
                && i_field(s, &["consecutive_failures"]) == 0
                && s_field(s, &["last_error"]).trim().is_empty()
                && s.pointer("/stats/lastSuccessAt")
                    .and_then(Value::as_str)
                    .is_some_and(|at| !at.is_empty())
        })
        .max_by_key(|s| s.pointer("/stats/lastSuccessAt").and_then(Value::as_str))
}

#[derive(Default, Debug)]
pub(super) struct Probe {
    pub ready: bool,
    pub answered: bool,
    pub staging: bool,
    pub offline: bool,
    pub checked: Vec<String>,
}

pub(super) fn probe(
    goal: Goal,
    selected: &str,
    versions: &[Value],
    qbit: &[Value],
    locked: bool,
) -> Probe {
    let mut result = Probe::default();
    let mut record = |kind: &str, v: &Value| {
        if goal.private() != (kind == "monarr_swarm")
            || (!goal.private() && selected != "any" && kind != selected)
        {
            return;
        }
        let label = match kind {
            "monarr_swarm" => "Mycelium",
            "qbittorrent" => "qBittorrent",
            "transmission" => "Transmission",
            "usenet" => "Usenet",
            _ => return,
        };
        let online = b_field(v, &["reachable"])
            && v.pointer("/freshness/state").and_then(Value::as_str) != Some("offline");
        let local = kind == "monarr_swarm" && s_field(v, &["api_version"]) == "swarm-v1";
        let writable = v.get("read_only").and_then(Value::as_bool) == Some(false);
        let usable = online || (goal == Goal::Stage && local);
        result.answered |= online;
        result.staging |= local;
        result.offline |= !online;
        result.ready |= usable && (goal == Goal::Monitor || (writable && !locked));
        let state = if online && writable {
            "Connected"
        } else if online {
            "Connected for viewing"
        } else if local {
            "Local staging only"
        } else {
            "No connection"
        };
        result.checked.push(format!("{label} · {state}"));
    };
    for v in qbit {
        record("qbittorrent", v);
    }
    for v in versions {
        let kind = s_field(v, &["backend"]);
        if kind == "qbittorrent" && !qbit.is_empty() {
            continue;
        }
        record(kind, v);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn task_requires_only_its_own_checked_connections() {
        let transmission = json!({"backend":"transmission","reachable":true,"read_only":false});
        let mycelium = json!({"backend":"monarr_swarm","api_version":"swarm-v1","reachable":false,"read_only":false});
        let versions = [transmission, mycelium];
        let test = |goal, kind| probe(goal, kind, &versions, &[], false).ready;
        assert!(test(Goal::Download, "transmission"));
        assert!(!test(Goal::Download, "qbittorrent"));
        assert!(test(Goal::Stage, "any"));
        assert!(!test(Goal::Share, "any"));
        assert_eq!(Goal::Stage.meter(false, true, false, false).0, 1);
        assert_eq!(Goal::Monitor.meter(false, true, false, false).1, 1);
        assert!(probe(Goal::Monitor, "any", &versions, &[], true).ready);
        assert!(!probe(Goal::Download, "any", &versions, &[], true).ready);
        assert!(!probe(Goal::Stage, "any", &[], &[], false).ready);
        let config = json!({"backend":"transmission","url":"https://localhost"});
        assert!(!probe(Goal::Download, "any", &[config], &[], false).ready);
    }
    #[test]
    fn checked_folders_and_sources_do_not_turn_green_on_configuration_alone() {
        let roots = json!({"folders":{"media":{"configured":1,"readable":1},"downloads":{"configured":1,"readable":0}}});
        assert!(folders_ready(&roots, Goal::Browse));
        assert!(!folders_ready(&roots, Goal::Download));
        let indexers = json!({"items":[
            {"name":"Unused","enabled":true,"searchable":true},
            {"name":"Offline","enabled":true,"searchable":true,"consecutive_failures":1,"stats":{"lastSuccessAt":"2026-03-11"}},
            {"name":"Live","enabled":true,"searchable":true,"stats":{"lastSuccessAt":"2026-03-10"}}
        ]});
        assert_eq!(
            s_field(checked_source(&indexers).unwrap(), &["name"]),
            "Live"
        );
        assert!(checked_source(&json!({"items":[{"enabled":true}]})).is_none());
    }
    #[test]
    fn hides_mycelium_goals_when_swarm_is_compiled_out_or_disabled() {
        assert!(!swarm_goal_visible(&[], &Value::Null));
        assert!(!swarm_goal_visible(
            &[json!({"id":"swarm","compiled":false,"state":"not_compiled"})],
            &json!({"modules":{"swarm":true}}),
        ));
        assert!(!swarm_goal_visible(
            &[json!({"id":"swarm","compiled":true,"state":"disabled","enabled":false})],
            &Value::Null,
        ));
        assert!(!swarm_goal_visible(
            &[],
            &json!({"modules":{"swarm":false}}),
        ));
        assert!(swarm_goal_visible(
            &[json!({"id":"swarm","compiled":true,"state":"running","enabled":true})],
            &Value::Null,
        ));
    }
}
