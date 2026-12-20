//! Native Usenet group controls apply to a single inspected submission.
use super::*;
use crate::api::{api_req, sbuf};

#[derive(Clone, PartialEq, Eq)]
struct Job {
    hash: String,
    added_at: String,
}

#[derive(Clone, PartialEq, Eq)]
struct Controls {
    generation: String,
    state: String,
    priority: i32,
    resume_at: Option<String>,
    eligible_at: Option<String>,
    space_blocked: bool,
    editable: bool,
    can_schedule: bool,
    can_pause: bool,
    can_resume: bool,
}

#[derive(Clone, PartialEq, Eq)]
enum Op {
    Pause,
    Resume,
    Schedule(i32),
}

fn opt_ts(v: Option<&Value>) -> Option<Option<String>> {
    match v {
        None | Some(Value::Null) => Some(None),
        Some(Value::String(s)) if s.is_empty() => Some(None),
        Some(Value::String(s)) => Some(Some(s.clone())),
        _ => None,
    }
}

impl Job {
    fn selected(hash: &str, detail: &Value, rows: &[TransferRow]) -> Option<Self> {
        let info = detail.get("info")?;
        let mut matching = rows.iter().filter(|row| row.hash == hash);
        let row = matching.next()?;
        if matching.next().is_some()
            || hash.len() != 40
            || !hash.bytes().all(|b| b.is_ascii_hexdigit())
            || row.added_at.is_empty()
            || row.backend != "usenet"
            || row.instance_id != "usenet"
            || !matches!(row.state.as_str(), "queued" | "paused")
            || s_field(info, &["info_hash"]) != hash
            || s_field(info, &["instance_id"]) != "usenet"
            || s_field(info, &["added_at"]) != row.added_at
            || s_field(info, &["backend"]) != "usenet"
            || s_field(info, &["state"]) != row.state
            || s_field(info, &["client_state"]) != row.client_state
        {
            return None;
        }
        Some(Self {
            hash: hash.into(),
            added_at: row.added_at.clone(),
        })
    }

    fn parse(&self, v: &Value) -> Option<Controls> {
        let generation = s_field(v, &["generation"]);
        let sched = v.get("schedule")?;
        let state = s_field(sched, &["state"]);
        if s_field(v, &["instance_id"]) != "usenet"
            || s_field(v, &["info_hash"]) != self.hash
            || generation.is_empty()
            || s_field(sched, &["info_hash"]) != self.hash
            || s_field(sched, &["added_at"]) != self.added_at
            || state.is_empty()
        {
            return None;
        }
        let priority = sched
            .get("priority")
            .and_then(Value::as_i64)
            .and_then(|n| i32::try_from(n).ok())?;
        let resume_at = opt_ts(sched.get("resume_at"))?;
        let eligible_at = opt_ts(sched.get("eligible_at"))?;
        let editable = b_field(sched, &["editable"]);
        let actions = arr_field(v, &["actions"]);
        let has = |name: &str| editable && actions.iter().any(|a| a.as_str() == Some(name));
        Some(Controls {
            generation: generation.into(),
            state: state.into(),
            priority,
            resume_at,
            eligible_at,
            space_blocked: b_field(sched, &["space_blocked"]),
            editable,
            can_schedule: has("schedule"),
            can_pause: state == "queued" && has("pause"),
            can_resume: state == "paused" && has("resume"),
        })
    }

    fn verify_post(&self, v: &Value, prev: &Controls, op: &Op) -> Option<Controls> {
        let next = self.parse(v)?;
        let ok = match op {
            Op::Pause => next.state == "paused",
            Op::Resume => next.state == "queued" && next.resume_at == prev.resume_at,
            Op::Schedule(p) => {
                next.priority == *p && next.resume_at == prev.resume_at && next.state == prev.state
            }
        };
        ok.then_some(next)
    }
}

impl Controls {
    fn payload(&self, op: &Op) -> Value {
        let operation = match op {
            Op::Pause => json!({ "action": "pause" }),
            Op::Resume => json!({ "action": "resume" }),
            Op::Schedule(priority) => json!({
                "action": "schedule",
                "priority": *priority,
                "resume_at": self.resume_at,
            }),
        };
        json!({
            "generation": self.generation,
            "operation": operation,
        })
    }

    fn summary(&self) -> String {
        let gate = self
            .resume_at
            .as_deref()
            .or(self.eligible_at.as_deref())
            .unwrap_or("none");
        sbuf!(
            "State ",
            self.state,
            " · Priority ",
            self.priority,
            " · Gate ",
            gate,
            if self.space_blocked {
                " · Space blocked"
            } else {
                ""
            }
        )
    }
}

#[derive(Clone, PartialEq, Eq)]
enum Step {
    Idle,
    Busy,
    Ready(Controls),
    ConfirmToggle(Controls),
    Finished(&'static str),
}

fn run(
    current: Memo<Option<Job>>,
    step: RwSignal<Step>,
    prio_in: RwSignal<String>,
    job: Job,
    req: Option<(Controls, Op)>,
) {
    let valid_step = matches!(
        (&req, step.try_get_untracked()),
        (None, Some(Step::Idle | Step::Ready(_) | Step::Finished(_)))
            | (Some((_, Op::Schedule(_))), Some(Step::Ready(_)))
            | (
                Some((_, Op::Pause | Op::Resume)),
                Some(Step::ConfirmToggle(_))
            )
    );
    if !valid_step || current.try_get_untracked().flatten().as_ref() != Some(&job) {
        return;
    }
    step.set(Step::Busy);
    spawn_local(async move {
        let active = || {
            step.try_get_untracked() == Some(Step::Busy)
                && current.try_get_untracked().flatten().as_ref() == Some(&job)
        };
        if !active() {
            return;
        }
        let path = sbuf!("/api/v1/transfers/", job.hash, "/usenet/usenet");
        match req {
            None => {
                let ctrl = api_req("GET", &path, None)
                    .await
                    .ok()
                    .and_then(|v| job.parse(&v));
                if !active() {
                    return;
                }
                if let Some(c) = ctrl {
                    prio_in.set(c.priority.to_string());
                    step.set(Step::Ready(c));
                } else {
                    step.set(Step::Finished("Controls unavailable for this group."));
                }
            }
            Some((ctrl, op)) => {
                let res = api_req("POST", &path, Some(ctrl.payload(&op))).await;
                if !active() {
                    return;
                }
                let next = res.ok().and_then(|v| job.verify_post(&v, &ctrl, &op));
                if let Some(c) = next {
                    prio_in.set(c.priority.to_string());
                    step.set(Step::Ready(c));
                } else {
                    step.set(Step::Finished(
                        "Group update unconfirmed. Reload controls to verify.",
                    ));
                }
            }
        }
    });
}

pub(super) fn panel(
    inspected_hash: RwSignal<Option<String>>,
    inspect_data: RwSignal<Value>,
    inspect_tab: RwSignal<String>,
    transfers: RwSignal<Vec<TransferRow>>,
) -> AnyView {
    // Inspector refreshes must neither poll controls nor reset an in-flight request.
    let current = Memo::new(move |_| {
        if inspect_tab.get() != "general" {
            return None;
        }
        let hash = inspected_hash.get()?;
        inspect_data.with(|detail| transfers.with(|rows| Job::selected(&hash, detail, rows)))
    });
    k::dyn_v(Box::new(move || {
        let Some(job) = current.get() else {
            return d::empty();
        };
        let step = RwSignal::new(Step::Idle);
        let prio_in = RwSignal::new(String::new());
        k::dyn_v(Box::new(move || {
            let job = job.clone();
            let children = match step.get() {
                Step::Idle => vec![
                    k::strong("Usenet group controls".into()),
                    k::btn(
                        "btn sm",
                        "Load controls",
                        Box::new(move || run(current, step, prio_in, job.clone(), None)),
                    ),
                ],
                Step::Busy => vec![k::div_text("field-hint", "Loading group controls…".into())],
                Step::Finished(msg) => vec![
                    k::div_text("field-hint", msg.into()),
                    k::btn(
                        "btn sm",
                        "Reload",
                        Box::new(move || run(current, step, prio_in, job.clone(), None)),
                    ),
                ],
                Step::Ready(ctrl) => {
                    let mut kids = vec![
                        k::strong("Usenet group controls".into()),
                        k::div_text("field-hint mono", ctrl.summary()),
                    ];
                    let mut row = Vec::new();
                    if ctrl.can_schedule {
                        let c = ctrl.clone();
                        let j = job.clone();
                        row.push(d::input_aria(
                            "number",
                            "input-sm mono w-76",
                            "Priority",
                            "Usenet priority",
                            prio_in,
                            None,
                        ));
                        row.push(k::btn(
                            "btn sm",
                            "Set priority",
                            Box::new(move || {
                                if let Ok(p) = prio_in.get_untracked().trim().parse::<i32>() {
                                    run(
                                        current,
                                        step,
                                        prio_in,
                                        j.clone(),
                                        Some((c.clone(), Op::Schedule(p))),
                                    );
                                }
                            }),
                        ));
                    }
                    if ctrl.can_pause || ctrl.can_resume {
                        let lbl = if ctrl.can_pause { "Pause" } else { "Resume" };
                        let cls = if ctrl.can_pause {
                            "btn sm"
                        } else {
                            "btn sm primary"
                        };
                        let c = ctrl.clone();
                        row.push(k::btn(
                            cls,
                            lbl,
                            Box::new(move || step.set(Step::ConfirmToggle(c.clone()))),
                        ));
                    }
                    if row.is_empty() {
                        kids.push(k::div_text(
                            "field-hint",
                            if ctrl.editable {
                                "No actions available."
                            } else {
                                "Group controls locked."
                            }
                            .into(),
                        ));
                    } else {
                        kids.push(k::div("flex wrap g-6 ai-c", row));
                    }
                    kids
                }
                Step::ConfirmToggle(ctrl) => {
                    let op = if ctrl.can_pause {
                        Op::Pause
                    } else {
                        Op::Resume
                    };
                    let title = if ctrl.can_pause {
                        "Pause this Usenet group?"
                    } else {
                        "Resume this Usenet group?"
                    };
                    let c_back = ctrl.clone();
                    let mut kids = vec![
                        k::strong(title.into()),
                        k::div_text("field-hint mono", ctrl.summary()),
                    ];
                    if !ctrl.can_pause && ctrl.resume_at.is_some() {
                        kids.push(k::div_text(
                            "field-hint",
                            "Existing time gate will be preserved.".into(),
                        ));
                    }
                    kids.push(k::div(
                        "flex wrap g-6",
                        vec![
                            k::btn(
                                "btn sm",
                                "Cancel",
                                Box::new(move || step.set(Step::Ready(c_back.clone()))),
                            ),
                            k::btn(
                                "btn sm primary",
                                if ctrl.can_pause {
                                    "Confirm pause"
                                } else {
                                    "Confirm resume"
                                },
                                Box::new(move || {
                                    run(
                                        current,
                                        step,
                                        prio_in,
                                        job.clone(),
                                        Some((ctrl.clone(), op.clone())),
                                    )
                                }),
                            ),
                        ],
                    ));
                    kids
                }
            };
            hk::div_role(
                "banner info",
                "",
                "status",
                "",
                vec![k::div("stack", children)],
            )
        }))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usenet_controls_require_current_native_owner_and_fresh_schedule() {
        let hash = "abcde".repeat(8);
        let added_at = "2026-12-01T03:04:05.123456Z";
        let detail = json!({"info": {
            "backend":"usenet", "info_hash":hash, "instance_id":"usenet",
            "state":"queued", "client_state":"queued", "added_at":added_at
        }});
        let row = TransferRow::from_value(&detail["info"]);
        let selected = |v: &Value| Job::selected(&hash, v, std::slice::from_ref(&row));
        let job = selected(&detail).unwrap();
        assert!(Job::selected(&hash, &detail, &[row.clone(), row.clone()]).is_none());
        for (key, value) in [
            ("backend", "qbittorrent"),
            ("instance_id", "nzb-one"),
            ("state", "paused"),
            ("client_state", "paused"),
            ("added_at", "2026-12-01T03:04:05.123457Z"),
            ("info_hash", "other"),
        ] {
            let mut stale = detail.clone();
            stale["info"][key] = value.into();
            assert!(selected(&stale).is_none());
        }

        let mut remote_row = row.clone();
        remote_row.instance_id = "nzb-one".into();
        let mut remote_detail = detail.clone();
        remote_detail["info"]["instance_id"] = "nzb-one".into();
        assert!(Job::selected(&hash, &remote_detail, &[remote_row]).is_none());

        let mut controls = json!({
            "instance_id": "usenet",
            "info_hash": hash,
            "generation": added_at,
            "actions": ["schedule", "pause"],
            "schedule": {
                "info_hash": hash,
                "added_at": added_at,
                "priority": 5,
                "resume_at": "2026-12-02T00:00:00Z",
                "eligible_at": null,
                "space_blocked": false,
                "editable": true,
                "state": "queued"
            }
        });
        let parsed = job.parse(&controls).unwrap();
        assert!(parsed.can_schedule && parsed.can_pause && !parsed.can_resume);

        for (key, value) in [
            ("instance_id", "nzb-one"),
            ("generation", ""),
            ("info_hash", "other"),
        ] {
            let mut stale = controls.clone();
            stale[key] = value.into();
            assert!(job.parse(&stale).is_none());
        }
        for (key, value) in [
            ("info_hash", "other"),
            ("added_at", "2026-12-01T03:04:05.123457Z"),
            ("state", ""),
        ] {
            let mut stale = controls.clone();
            stale["schedule"][key] = value.into();
            assert!(job.parse(&stale).is_none());
        }

        let sched_body = parsed.payload(&Op::Schedule(9));
        assert!(sched_body.get("remote_id").is_none());
        assert_eq!(
            sched_body["operation"]["resume_at"].as_str(),
            Some("2026-12-02T00:00:00Z")
        );

        let mut paused = controls.clone();
        paused["actions"] = json!(["schedule", "resume"]);
        paused["schedule"]["state"] = "paused".into();
        assert!(job.verify_post(&paused, &parsed, &Op::Pause).is_some());

        let mut resumed = controls.clone();
        resumed["schedule"]["state"] = "queued".into();
        assert!(job
            .verify_post(&resumed, &job.parse(&paused).unwrap(), &Op::Resume)
            .is_some());
        resumed["schedule"]["resume_at"] = Value::Null;
        assert!(job
            .verify_post(&resumed, &job.parse(&paused).unwrap(), &Op::Resume)
            .is_none());

        controls["schedule"]["editable"] = json!(false);
        let locked = job.parse(&controls).unwrap();
        assert!(!locked.can_schedule && !locked.can_pause && !locked.can_resume);
    }
}
