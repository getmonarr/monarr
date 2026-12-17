use std::collections::HashSet;

use monarr_racer::store::{
    generate_announce_id, is_blocked_btn_support_channel, is_forbidden_irc_invite_tokens,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tear_host::{
    expect_eq, serve_tests, Choice, Failure, Host, HostCtx, Hosts, Sent, Test, TestInfo, World,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RacerPolicyAction {
    GenerateAnnounceId,
    CheckChannel(String),
    CheckInvite(String, String),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct RacerPolicySnap {
    pub generated_count: usize,
    pub last_id_len: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct RacerPolicyState {
    pub seen_ids: HashSet<String>,
}

#[derive(Default)]
pub struct RacerPolicyApp {
    pub ids: Vec<String>,
}

pub struct RacerPolicyHost;

impl Host for RacerPolicyHost {
    type App = RacerPolicyApp;
    type Action = RacerPolicyAction;
    type Reply = Value;
    type Snap = RacerPolicySnap;

    fn open(&self, _ctx: &HostCtx) -> Result<RacerPolicyApp, Failure> {
        Ok(RacerPolicyApp::default())
    }

    fn act(
        &self,
        app: &mut RacerPolicyApp,
        action: RacerPolicyAction,
        _ctx: &HostCtx,
    ) -> Result<Value, Failure> {
        match action {
            RacerPolicyAction::GenerateAnnounceId => {
                let id = generate_announce_id();
                app.ids.push(id.clone());
                Ok(Value::String(id))
            }
            RacerPolicyAction::CheckChannel(chan) => {
                Ok(Value::Bool(is_blocked_btn_support_channel(&chan)))
            }
            RacerPolicyAction::CheckInvite(bot, cmd) => {
                Ok(Value::Bool(is_forbidden_irc_invite_tokens(&bot, &cmd)))
            }
        }
    }

    fn observe(&self, app: &RacerPolicyApp, _ctx: &HostCtx) -> Option<RacerPolicySnap> {
        Some(RacerPolicySnap {
            generated_count: app.ids.len(),
            last_id_len: app.ids.last().map(|s| s.len()).unwrap_or(0),
        })
    }
}

pub struct RacerPolicyTest;

impl Test for RacerPolicyTest {
    type State = RacerPolicyState;
    type Action = RacerPolicyAction;

    fn info(&self) -> TestInfo {
        TestInfo {
            id: "racer-policy".to_owned(),
            description: Some(
                "Racer announce ID uniqueness and BTN/IRC policy invariants".to_owned(),
            ),
            max_steps: Some(16),
            bug: None,
            services: None,
            hosts: vec!["racer".to_owned()],
            concurrency: None,
            allow_pending: None,
            processes: None,
        }
    }

    fn hosts(&self) -> Hosts {
        Hosts::new().host("racer", RacerPolicyHost)
    }

    fn state(&self) -> RacerPolicyState {
        RacerPolicyState::default()
    }

    fn choices(&self, _w: &World<'_, RacerPolicyState>) -> Vec<Choice<RacerPolicyAction>> {
        vec![
            Choice::exact(RacerPolicyAction::GenerateAnnounceId).weight(3),
            Choice::exact(RacerPolicyAction::CheckChannel("#BTN-Support".to_owned())),
            Choice::exact(RacerPolicyAction::CheckChannel(
                "#btn-support extra".to_owned(),
            )),
            Choice::exact(RacerPolicyAction::CheckChannel("#announce".to_owned())),
            Choice::exact(RacerPolicyAction::CheckInvite(
                "CableGuy".to_owned(),
                "irckey".to_owned(),
            )),
            Choice::exact(RacerPolicyAction::CheckInvite(
                "AnnounceBot".to_owned(),
                "grab".to_owned(),
            )),
        ]
    }

    fn act(
        &self,
        w: &mut World<'_, RacerPolicyState>,
        action: RacerPolicyAction,
    ) -> Result<(), Failure> {
        w.send("racer", action);
        Ok(())
    }

    fn reply(
        &self,
        w: &mut World<'_, RacerPolicyState>,
        sent: &Sent,
        reply: Value,
    ) -> Result<(), Failure> {
        let action: RacerPolicyAction = serde_json::from_value(sent.action.clone())
            .map_err(|e| Failure::assert("decode-action", format!("{e}")))?;
        match action {
            RacerPolicyAction::GenerateAnnounceId => {
                let id = reply.as_str().ok_or_else(|| {
                    Failure::assert("id-is-str", "expected string reply".to_owned())
                })?;
                if id.len() != 19 || !id.starts_with("ann-") {
                    return Err(Failure::assert(
                        "id-format",
                        format!("unexpected announce id format: {id}"),
                    ));
                }
                if !w.state.seen_ids.insert(id.to_owned()) {
                    return Err(Failure::assert(
                        "id-unique",
                        format!("duplicate announce id: {id}"),
                    ));
                }
            }
            RacerPolicyAction::CheckChannel(chan) => {
                let blocked = reply
                    .as_bool()
                    .ok_or_else(|| Failure::assert("channel-type", "expected a boolean"))?;
                let expected = chan.to_ascii_lowercase().starts_with("#btn-support");
                expect_eq!("btn-support-blocked", blocked, expected);
            }
            RacerPolicyAction::CheckInvite(bot, cmd) => {
                let forbidden = reply
                    .as_bool()
                    .ok_or_else(|| Failure::assert("invite-type", "expected a boolean"))?;
                let expected = bot.eq_ignore_ascii_case("cableguy")
                    || cmd.to_ascii_lowercase().contains("irckey");
                expect_eq!("irc-invite-forbidden", forbidden, expected);
            }
        }
        Ok(())
    }

    fn check(&self, w: &World<'_, RacerPolicyState>) -> Result<(), Failure> {
        let app = w.app::<RacerPolicyApp>("racer");
        expect_eq!("id-count", app.ids.len(), w.state.seen_ids.len());
        Ok(())
    }
}

fn main() -> std::io::Result<()> {
    serve_tests(vec![Box::new(RacerPolicyTest)])
}

// Exercise the same model locally without requiring the external Tear CLI.
#[test]
fn racer_policy_across_repeated_actions() {
    use tear_host::{ErasedTest, OpenParams, RequestInfo};
    use tear_protocol::ChoiceWire;

    let model: &dyn ErasedTest = &RacerPolicyTest;
    let mut trial = model
        .open(&OpenParams {
            seed: 1,
            now_ns: 0,
            services: Default::default(),
            bug: None,
            data_dir: String::new(),
            shared_dir: None,
            record_dir: None,
        })
        .unwrap();
    let mut request = RequestInfo {
        request_id: 1,
        now_ns: 0,
        step: 0,
        begin_step: false,
        calls: None,
    };
    let choices = model.choices(&mut *trial, &request).unwrap();
    assert!(!choices.is_empty());
    for choice in choices.iter().chain(&choices) {
        let ChoiceWire::Exact { action, .. } = choice else {
            panic!("expected an exact Racer policy action");
        };
        request.step += 1;
        request.begin_step = true;
        model.act(&mut *trial, &request, action, None).unwrap();
        request.begin_step = false;
        model.settle(&mut *trial, &request).unwrap();
        model.reply(&mut *trial, &request).unwrap();
        model.check(&mut *trial, &request).unwrap();
    }
    let state = model.state(&*trial).unwrap().unwrap();
    assert_eq!(state["seen_ids"].as_array().unwrap().len(), 2);
    model.close(trial);
}
