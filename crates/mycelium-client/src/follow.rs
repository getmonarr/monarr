//! Operator proof creation runs in the invoking CLI. Only the signed,
//! short-lived assertion can cross the Monarr local relay.
use super::{post, sign, state, verify, Client};
use mycelium_api::follow::{Authorization, Call, Command, View, PROOF_SECONDS};
use mycelium_api::{nonce, now, Error, Message, Product, Request, Response, Result, Scope, Signed};
use std::path::Path;

pub fn authorize(pin: &Path, product: Product, command: Command) -> Result<Signed<Authorization>> {
    command.validate()?;
    let (key, grant) = state::operator(pin, product)?;
    let body = Authorization {
        grant_digest: grant.fingerprint(),
        nonce: nonce(),
        expires_at: now()?.saturating_add(PROOF_SECONDS),
        command,
    };
    Ok(Signed {
        signature: sign(&key, &body.bytes()),
        body,
    })
}

impl Client {
    pub async fn follow(&self, socket: &Path, proof: Signed<Authorization>) -> Result<View> {
        let key = self
            .grant
            .follow_operator
            .as_deref()
            .ok_or(Error::ScopeRequired)?;
        if !verify(key, &proof) {
            return Err(Error::OperatorDenied);
        }
        proof.body.validate(&self.grant, now()?)?;
        self.exchange(socket, Scope::Follows, |mut sender, welcome| async move {
            let command = proof.body.command.clone();
            let call = Call {
                session: welcome.fingerprint(),
                authorization: proof,
            };
            let expected = call.fingerprint();
            let request = Request::Follow(Box::new(self.signed(call)));
            let Response::Follow(reply) = post(&mut sender, request).await? else {
                return Err(Error::InvalidOwnerReply);
            };
            if !verify(self.profile(), &reply) || reply.body.call_digest != expected {
                return Err(Error::InvalidOwnerReply);
            }
            reply.body.view.validate(&command, &welcome, now()?)?;
            Ok(reply.body.view)
        })
        .await
    }
}

#[cfg(feature = "cli")]
pub mod cli {
    use super::*;
    use mycelium_api::follow::{Action, Change, Target};

    #[derive(Clone, Debug, clap::Args)]
    pub struct Options {
        /// The operator's private pin file for this installation (GRANT_ID.json).
        #[arg(long)]
        operator: std::path::PathBuf,
        #[command(subcommand)]
        command: Subcommand,
    }

    #[derive(Clone, Debug, clap::Subcommand)]
    enum Subcommand {
        /// Preview a local subscription. Read releases first. Never reserves a file or credits.
        Preview {
            id: String,
            revision: String,
            /// Stop following the exact revision in your snapshot, even after withdrawal.
            #[arg(long)]
            remove: bool,
            /// Optional 32-character lowercase hex idempotency key. Defaults to a fresh ID.
            #[arg(long)]
            request: Option<String>,
        },
        /// Confirm exactly the plan displayed by preview. Retrying returns the original receipt.
        Commit {
            #[arg(long)]
            request: String,
            #[arg(long)]
            confirmation: String,
            #[arg(long)]
            digest: String,
        },
        /// Look up this installation's accepted request after a lost reply.
        Operation { request: String },
        /// Read the operator's current subscriptions and an event cursor.
        Snapshot,
        /// Replay private changes since a snapshot or previous page.
        Events {
            #[arg(long)]
            after: String,
            #[arg(long, default_value_t=mycelium_api::DEFAULT_LIMIT)]
            limit: u8,
        },
    }

    impl Options {
        pub fn sign(self, product: Product) -> Result<Signed<Authorization>> {
            let command = match self.command {
                Subcommand::Preview {
                    id,
                    revision,
                    remove,
                    request,
                } => Command::PreviewAction {
                    change: Change {
                        action: if remove {
                            Action::Unfollow
                        } else {
                            Action::Follow
                        },
                        target: Target { id, revision },
                    },
                    request_id: request.unwrap_or_else(nonce),
                },
                Subcommand::Commit {
                    request,
                    confirmation,
                    digest,
                } => Command::CommitAction {
                    request_id: request,
                    confirmation,
                    digest,
                },
                Subcommand::Operation { request } => Command::GetOperation {
                    request_id: request,
                },
                Subcommand::Snapshot => Command::GetSnapshot {},
                Subcommand::Events { after, limit } => Command::ListEvents { after, limit },
            };
            authorize(&self.operator, product, command)
        }
    }
}
