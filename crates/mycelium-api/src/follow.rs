//! A private subscription is the only mutation on this endpoint. The
//! operator signs one exact command. The installation countersigns that
//! assertion in a fresh owner session. Neither proof substitutes for the other.
use super::{
    is_id, valid_cursor, Error, Grant, Message, Result, Scope, Signed, Welcome, MAX_LIMIT,
};
use serde::{Deserialize, Serialize};

pub const PATH: &str = "/control/v1/follows";
pub const PROOF_SECONDS: u64 = 30;
pub const PLAN_SECONDS: u64 = 90;
pub const MAX_FOLLOWS: usize = 64;
pub const REPLAY_WINDOW: u64 = 256;

fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    pub id: String,
    pub revision: String,
}

impl Target {
    pub fn valid(&self) -> bool {
        is_id(&self.id) && is_id(&self.revision)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Follow,
    Unfollow,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    pub action: Action,
    pub target: Target,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    PreviewAction {
        change: Change,
        request_id: String,
    },
    CommitAction {
        request_id: String,
        confirmation: String,
        digest: String,
    },
    GetOperation {
        request_id: String,
    },
    GetSnapshot {},
    ListEvents {
        after: String,
        limit: u8,
    },
}

impl Command {
    pub fn validate(&self) -> Result<()> {
        let valid = match self {
            Self::PreviewAction { change, request_id } => {
                change.target.valid() && is_id(request_id)
            }
            Self::CommitAction {
                request_id,
                confirmation,
                digest,
            } => is_id(request_id) && is_id(confirmation) && valid_digest(digest),
            Self::GetOperation { request_id } => is_id(request_id),
            Self::GetSnapshot {} => true,
            Self::ListEvents { after, limit } => {
                valid_cursor(after) && (1..=MAX_LIMIT).contains(limit)
            }
        };
        valid.then_some(()).ok_or(Error::InvalidRequest)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Authorization {
    pub grant_digest: String,
    pub nonce: String,
    pub expires_at: u64,
    pub command: Command,
}

impl Message for Authorization {
    const DOMAIN: &'static str = "follow.authorization";
}

impl Authorization {
    pub fn validate(&self, grant: &Grant, now: u64) -> Result<()> {
        if !grant.valid()
            || grant.follow_operator.is_none()
            || self.grant_digest != grant.fingerprint()
            || !is_id(&self.nonce)
            || self.expires_at <= now
            || self.expires_at > now.saturating_add(PROOF_SECONDS)
        {
            return Err(Error::OperatorDenied);
        }
        self.command.validate()
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Call {
    pub session: String,
    pub authorization: Signed<Authorization>,
}

impl Message for Call {
    const DOMAIN: &'static str = "follow.call";
}

/// The only supported terms require no membership, storage or coordinator
/// authority. A later acquisition needs a separate scope and new consent.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Purpose {
    PrivateSubscription,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub change: Change,
    pub title: Option<String>,
    pub request_id: String,
    pub confirmation: String,
    pub grant_digest: String,
    pub generation: String,
    pub base_sequence: u64,
    pub expires_at: u64,
    pub purpose: Purpose,
    pub payload_bytes: u64,
    pub credits: u64,
}

impl Message for Plan {
    const DOMAIN: &'static str = "follow.plan";
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Event {
    pub id: String,
    pub sequence: u64,
    pub change: Change,
}

impl Event {
    pub fn valid(&self) -> bool {
        is_id(&self.id) && self.sequence > 0 && self.change.target.valid()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Operation {
    pub request_id: String,
    pub digest: String,
    pub committed_at: u64,
    pub event: Event,
}

impl Operation {
    pub fn valid(&self) -> bool {
        is_id(&self.request_id)
            && valid_digest(&self.digest)
            && self.committed_at > 0
            && self.event.valid()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum View {
    Preview {
        plan: Plan,
        digest: String,
    },
    Operation(Operation),
    Snapshot {
        sequence: u64,
        follows: Vec<Target>,
        cursor: String,
    },
    Events {
        from: u64,
        through: u64,
        events: Vec<Event>,
        cursor: String,
        more: bool,
    },
}

impl View {
    pub fn validate(&self, command: &Command, welcome: &Welcome, now: u64) -> Result<()> {
        command.validate()?;
        if !welcome.scopes.contains(&Scope::Follows) {
            return Err(Error::ScopeRequired);
        }
        let valid = match (self, command) {
            (Self::Preview { plan, digest }, Command::PreviewAction { change, request_id }) => {
                plan.request_id == *request_id
                    && plan.change == *change
                    && plan.grant_digest == welcome.grant_digest
                    && plan.generation == welcome.generation
                    && plan.payload_bytes == 0
                    && plan.credits == 0
                    && plan.expires_at > now
                    && plan.expires_at <= now.saturating_add(PLAN_SECONDS)
                    && is_id(&plan.confirmation)
                    && plan.fingerprint() == *digest
                    && match (&plan.title, change.action) {
                        (Some(title), Action::Follow) => {
                            !title.trim().is_empty()
                                && title.len() <= 512
                                && !title.chars().any(char::is_control)
                        }
                        (None, Action::Unfollow) => true,
                        _ => false,
                    }
            }
            (
                Self::Operation(op),
                Command::CommitAction {
                    request_id, digest, ..
                },
            ) => op.valid() && op.request_id == *request_id && op.digest == *digest,
            (Self::Operation(op), Command::GetOperation { request_id }) => {
                op.valid() && op.request_id == *request_id
            }
            (
                Self::Snapshot {
                    sequence,
                    follows,
                    cursor,
                },
                Command::GetSnapshot {},
            ) => {
                valid_cursor(cursor)
                    && follows.len() <= MAX_FOLLOWS
                    && follows.len() as u64 <= *sequence
                    && follows.iter().all(Target::valid)
                    && follows.windows(2).all(|w| w[0].id < w[1].id)
            }
            (
                Self::Events {
                    from,
                    through,
                    events,
                    cursor,
                    more,
                },
                Command::ListEvents { after, limit },
            ) => {
                valid_cursor(cursor)
                    && (events.is_empty() == (cursor == after))
                    && events.len() <= usize::from(*limit)
                    && (!more || events.len() == usize::from(*limit))
                    && from.checked_add(events.len() as u64) == Some(*through)
                    && events.iter().enumerate().all(|(i, e)| {
                        e.valid()
                            && e.sequence == *from + i as u64 + 1
                            && events[..i].iter().all(|other| other.id != e.id)
                    })
            }
            _ => false,
        };
        valid.then_some(()).ok_or(Error::InvalidOwnerReply)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    pub call_digest: String,
    pub view: View,
}

impl Message for Receipt {
    const DOMAIN: &'static str = "follow.receipt";
}
